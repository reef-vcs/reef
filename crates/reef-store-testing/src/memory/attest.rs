//! Attestations over `reef.store.v1` (ADR 0127 decision 11): evidence,
//! provenance and their witnesses, verified with `reef-evidence` and never
//! re-encoded.

use std::collections::{BTreeMap, HashSet};

use reef_api::store::v1;
use reef_evidence::keys::{KeyId, PublicKey};
use reef_evidence::session::{self, Authority, IssuerKind};
use reef_evidence::sigstore::{TrustedRoot, check_sigstore_bundle};
use reef_evidence::witness::{self, MAX_WITNESS_ENVELOPE};
use reef_evidence::{Invalid, MAX_ENVELOPE_BYTES, Verified, provenance};
use tonic::Status;

use crate::memory::objects::ts;
use crate::memory::refs::invalid_page_token;
use crate::memory::{
    MAX_ATTESTATIONS, MAX_BATCH_BYTES, MAX_RESPONSE_WITNESSES, MAX_WITNESSES, Shared, StoredAtt,
    StoredWitness, fingerprint, invalid_argument, make_token, now_ms, page_size, parse_token,
    resolved_repo,
};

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

fn attestation_invalid(index: usize, witness: Option<usize>, why: &str, message: String) -> Status {
    let mut metadata = BTreeMap::from([
        ("index".to_owned(), index.to_string()),
        ("why".to_owned(), why.to_owned()),
    ]);
    if let Some(witness) = witness {
        metadata.insert("witness".to_owned(), witness.to_string());
    }
    invalid_argument(reef_api::error::ATTESTATION_INVALID, message, metadata)
}

struct CheckedAtt {
    canonical: Vec<u8>,
    id: String,
    subject_key: String,
    subject_hex: String,
    predicate_type: String,
}

/// Checks one attestation as ADR 0055 decision 7 defines valid.
fn check_attestation(
    att: &v1::Attestation,
    index: usize,
    trusted_root: &TrustedRoot,
) -> Result<(CheckedAtt, Vec<StoredWitness>), Status> {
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
    let checked = match Verified::check(&att.envelope, &att.public_key) {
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
            CheckedAtt {
                canonical: verified.canonical,
                id: verified.id,
                subject_key,
                subject_hex,
                predicate_type: verified.statement.predicate_type,
            }
        }
        Err(evidence_error) => match provenance::check(&att.envelope, &att.public_key) {
            Ok(checked) => CheckedAtt {
                canonical: checked.canonical,
                id: checked.id,
                subject_key: provenance::GIT_COMMIT.to_owned(),
                subject_hex: checked.record.commit_id,
                predicate_type: provenance::PROVENANCE_PREDICATE_TYPE.to_owned(),
            },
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
    if !att.certificate.is_empty() {
        let signer = PublicKey::from_spki(&att.public_key)
            .map_err(|error| attestation_invalid(index, None, "certificate", error.to_string()))?;
        let bound_key_id = if att.issuer_public_key.is_empty() {
            // A Sigstore keyless binding travels as the bundle in
            // `certificate`, verified against the store's trusted root
            // (ADR 0127 decision 11, ADR 0066).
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
        let checked = witness::check_witness(&entry.envelope, &entry.public_key, &checked.id)
            .map_err(|error| {
                attestation_invalid(
                    index,
                    Some(witness_index),
                    why_of(&error),
                    error.to_string(),
                )
            })?;
        let key_id = checked.key_id().to_owned();
        if key_ids.insert(key_id.clone()) {
            witnesses.push(StoredWitness {
                key_id,
                envelope: entry.envelope.clone(),
                public_key: entry.public_key.clone(),
            });
        }
    }
    Ok((checked, witnesses))
}

/// One stored attestation as a response carries it, with at most four
/// witnesses: `preferred` key ids first, then the earliest stored.
fn wire_attestation(stored: &StoredAtt, preferred: &[String]) -> v1::StoredAttestation {
    let mut chosen: Vec<&StoredWitness> = Vec::new();
    let mut used: HashSet<&str> = HashSet::new();
    for key_id in preferred {
        if chosen.len() >= MAX_RESPONSE_WITNESSES {
            break;
        }
        if let Some(found) = stored
            .witnesses
            .iter()
            .find(|witness| &witness.key_id == key_id)
            && used.insert(found.key_id.as_str())
        {
            chosen.push(found);
        }
    }
    for found in &stored.witnesses {
        if chosen.len() >= MAX_RESPONSE_WITNESSES {
            break;
        }
        if used.insert(found.key_id.as_str()) {
            chosen.push(found);
        }
    }
    v1::StoredAttestation {
        attestation: Some(v1::Attestation {
            envelope: stored.envelope.clone(),
            public_key: stored.public_key.clone(),
            certificate: stored.certificate.clone(),
            issuer_public_key: stored.issuer_public_key.clone(),
            witnesses: chosen
                .into_iter()
                .map(|entry| v1::Witness {
                    envelope: entry.envelope.clone(),
                    public_key: entry.public_key.clone(),
                })
                .collect(),
        }),
        id: stored.id.clone(),
        sequence: stored.sequence,
        added_at: Some(ts(stored.added_at_ms)),
        change_ids: stored.change_ids.clone(),
    }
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

fn stored_bytes(stored: &StoredAtt) -> usize {
    let witnesses: usize = stored
        .witnesses
        .iter()
        .map(|w| w.envelope.len().saturating_add(w.public_key.len()))
        .fold(0usize, usize::saturating_add);
    stored
        .envelope
        .len()
        .saturating_add(stored.public_key.len())
        .saturating_add(stored.certificate.len())
        .saturating_add(stored.issuer_public_key.len())
        .saturating_add(witnesses)
}

/// `PutAttestations` (ADR 0127 decision 11).
pub(crate) fn put_attestations(
    shared: &Shared,
    request: v1::PutAttestationsRequest,
) -> Result<v1::PutAttestationsResponse, Status> {
    if request.attestations.is_empty() {
        return Err(invalid_argument(
            "",
            "PutAttestations takes at least 1 attestation",
            BTreeMap::new(),
        ));
    }
    if request.attestations.len() > MAX_ATTESTATIONS {
        return Err(invalid_argument(
            reef_api::error::BATCH_TOO_LARGE,
            format!(
                "PutAttestations takes at most {MAX_ATTESTATIONS} attestations, not {}",
                request.attestations.len()
            ),
            BTreeMap::new(),
        ));
    }
    let bytes: usize = request
        .attestations
        .iter()
        .map(attestation_bytes)
        .fold(0usize, usize::saturating_add);
    if bytes > MAX_BATCH_BYTES {
        return Err(invalid_argument(
            reef_api::error::BATCH_TOO_LARGE,
            format!("PutAttestations carries {bytes} bytes; at most {MAX_BATCH_BYTES}"),
            BTreeMap::new(),
        ));
    }
    let mut validated = Vec::with_capacity(request.attestations.len());
    for (index, att) in request.attestations.iter().enumerate() {
        validated.push(check_attestation(att, index, &shared.trusted_root)?);
    }
    let mut data = shared.lock();
    let repo_id = resolved_repo(&data, &request.repository)?;
    let now = now_ms(data.clock_offset);
    let Some(mut repo) = data.repos.get(&repo_id).cloned() else {
        return Err(crate::memory::repository_not_found(&request.repository));
    };
    let mut responses = Vec::with_capacity(validated.len());
    for (index, ((checked, witnesses), att)) in
        validated.into_iter().zip(&request.attestations).enumerate()
    {
        if let Some(position) = repo.attestations.iter().position(|a| a.id == checked.id) {
            let mut updated = repo.attestations[position].clone();
            let mut gained = false;
            for (witness_index, witness) in witnesses.into_iter().enumerate() {
                if updated
                    .witnesses
                    .iter()
                    .any(|existing| existing.key_id == witness.key_id)
                {
                    continue;
                }
                if updated.witnesses.len() >= MAX_WITNESSES {
                    return Err(attestation_invalid(
                        index,
                        Some(witness_index),
                        "witnesses",
                        format!("an attestation keeps at most {MAX_WITNESSES} witnesses"),
                    ));
                }
                updated.witnesses.push(witness);
                gained = true;
            }
            for change_id in &request.change_ids {
                if !updated.change_ids.contains(change_id) {
                    updated.change_ids.push(change_id.clone());
                }
            }
            if gained {
                let sequence = repo.attestation_sequence + 1;
                repo.attestation_sequence = sequence;
                updated.sequence = sequence;
            }
            responses.push(wire_attestation(&updated, &[]));
            repo.attestations[position] = updated;
        } else {
            if witnesses.len() > MAX_WITNESSES {
                return Err(attestation_invalid(
                    index,
                    Some(MAX_WITNESSES),
                    "witnesses",
                    format!("an attestation keeps at most {MAX_WITNESSES} witnesses"),
                ));
            }
            let sequence = repo.attestation_sequence + 1;
            repo.attestation_sequence = sequence;
            let mut change_ids = Vec::new();
            for change_id in &request.change_ids {
                if !change_ids.contains(change_id) {
                    change_ids.push(change_id.clone());
                }
            }
            let stored = StoredAtt {
                id: checked.id,
                sequence,
                added_at_ms: now,
                envelope: checked.canonical,
                public_key: att.public_key.clone(),
                certificate: att.certificate.clone(),
                issuer_public_key: att.issuer_public_key.clone(),
                witnesses,
                change_ids,
                subject_key: checked.subject_key,
                subject_hex: checked.subject_hex,
                predicate_type: checked.predicate_type,
            };
            responses.push(wire_attestation(&stored, &[]));
            repo.attestations.push(stored);
        }
    }
    data.repos.insert(repo_id, repo);
    drop(data);
    shared.bump();
    Ok(v1::PutAttestationsResponse { stored: responses })
}

/// `ListAttestations` (ADR 0127 decision 11).
pub(crate) fn list_attestations(
    shared: &Shared,
    request: v1::ListAttestationsRequest,
) -> Result<v1::ListAttestationsResponse, Status> {
    let limit = page_size(request.page_size)?;
    let data = shared.lock();
    let repo_id = resolved_repo(&data, &request.repository)?;
    let repo = &data.repos[&repo_id];
    let mut parts: Vec<Vec<u8>> = vec![
        b"list_attestations".to_vec(),
        repo_id.as_bytes().to_vec(),
        request.after_sequence.to_be_bytes().to_vec(),
    ];
    for subject in &request.subjects {
        parts.push(subject.key.as_bytes().to_vec());
        parts.push(subject.hex.as_bytes().to_vec());
    }
    parts.push(vec![0xfe]);
    for predicate in &request.predicate_types {
        parts.push(predicate.as_bytes().to_vec());
    }
    parts.push(vec![0xfd]);
    for change_id in &request.change_ids {
        parts.push(change_id.as_bytes().to_vec());
    }
    parts.push(vec![0xfc]);
    for id in &request.ids {
        parts.push(id.as_bytes().to_vec());
    }
    let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
    let fp = fingerprint(&refs);
    let offset = if request.page_token.is_empty() {
        0
    } else {
        parse_token(&request.page_token, fp, repo.attestations.len())
            .ok_or_else(invalid_page_token)?
    };
    let mut matching: Vec<&StoredAtt> = repo
        .attestations
        .iter()
        .filter(|stored| {
            stored.sequence > request.after_sequence
                && (request.subjects.is_empty()
                    || request.subjects.iter().any(|subject| {
                        subject.key == stored.subject_key && subject.hex == stored.subject_hex
                    }))
                && (request.predicate_types.is_empty()
                    || request.predicate_types.contains(&stored.predicate_type))
                && (request.change_ids.is_empty()
                    || request
                        .change_ids
                        .iter()
                        .any(|id| stored.change_ids.contains(id)))
                && (request.ids.is_empty() || request.ids.contains(&stored.id))
        })
        .collect();
    matching.sort_by_key(|stored| stored.sequence);
    let start = offset.min(matching.len());
    let mut chosen: Vec<&StoredAtt> = Vec::new();
    let mut bytes = 0usize;
    let mut end = start;
    for stored in &matching[start..] {
        if chosen.len() >= limit {
            break;
        }
        let size = stored_bytes(stored);
        if !chosen.is_empty() && bytes + size > MAX_BATCH_BYTES {
            break;
        }
        bytes += size;
        chosen.push(stored);
        end += 1;
    }
    let attestations = chosen
        .iter()
        .map(|stored| wire_attestation(stored, &request.witness_key_ids))
        .collect();
    let next_page_token = if end < matching.len() {
        make_token(fp, end)
    } else {
        String::new()
    };
    Ok(v1::ListAttestationsResponse {
        attestations,
        next_page_token,
    })
}
