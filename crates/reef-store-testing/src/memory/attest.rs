//! Attestations over `reef.store.v1` (ADR 0127 decision 11), driving
//! `reef-store-core`: evidence, provenance and their witnesses, verified with
//! `reef-evidence` and never re-encoded.

use reef_api::store::v1;
use reef_store_core::attest::{
    Existing, att_chain, change_ids_of, merge, page_weight, response_witnesses, validate_list,
    validate_put,
};
use reef_store_core::errors::{invalid_page_token, repository_not_found};
use reef_store_core::limits::MAX_BATCH_BYTES;
use reef_store_core::tokens::{Cursor, fingerprint, make, parse};
use tonic::Status;

use crate::memory::access::Granted;
use crate::memory::objects::{now_ms, ts};
use crate::memory::{Shared, StoredAtt};

/// One stored attestation as a response carries it, with at most four
/// witnesses: `preferred` key ids first, then the earliest stored.
fn wire_attestation(stored: &StoredAtt, preferred: &[String]) -> v1::StoredAttestation {
    v1::StoredAttestation {
        attestation: Some(v1::Attestation {
            envelope: stored.envelope.clone(),
            public_key: stored.public_key.clone(),
            certificate: stored.certificate.clone(),
            issuer_public_key: stored.issuer_public_key.clone(),
            witnesses: response_witnesses(&stored.witnesses, preferred),
        }),
        id: stored.id.clone(),
        sequence: stored.sequence,
        added_at: Some(ts(stored.added_at_ms)),
        change_ids: stored.change_ids.clone(),
    }
}

/// One stored attestation as `PutAttestations` acknowledges it: without the
/// attestation, so the answer's size does not depend on what is stored.
fn acknowledgement(stored: &StoredAtt) -> v1::StoredAttestation {
    v1::StoredAttestation {
        attestation: None,
        id: stored.id.clone(),
        sequence: stored.sequence,
        added_at: Some(ts(stored.added_at_ms)),
        change_ids: stored.change_ids.clone(),
    }
}

fn key_ids(stored: &StoredAtt) -> Vec<String> {
    stored
        .witnesses
        .iter()
        .map(|witness| witness.key_id.clone())
        .collect()
}

/// `PutAttestations` (ADR 0127 decision 11).
pub(crate) fn put_attestations(
    shared: &Shared,
    granted: &Granted,
    request: v1::PutAttestationsRequest,
) -> Result<v1::PutAttestationsResponse, Status> {
    let validated = validate_put(&request, &shared.trusted_root)?;
    let mut data = shared.lock();
    let repo_id = granted.id().to_owned();
    let now = now_ms(data.clock_offset);
    let Some(mut repo) = data.repos.get(&repo_id).cloned() else {
        return Err(repository_not_found(&request.repository));
    };
    let mut rows = Vec::with_capacity(validated.len());
    // The rows that take a new sequence, each once, in the order the put first
    // changes them.
    let mut changed = Vec::new();
    for (index, checked) in validated.into_iter().enumerate() {
        let found = repo.attestations.iter().position(|a| a.id == checked.id);
        let existing = found.map(|position| {
            let held = &repo.attestations[position];
            Existing {
                key_ids: key_ids(held),
                change_ids: held.change_ids.clone(),
                certificate: held.certificate.clone(),
                issuer_public_key: held.issuer_public_key.clone(),
            }
        });
        let linked = change_ids_of(&request, index);
        let merged = merge(index, existing.as_ref(), &checked, &linked)?;
        let position = found.unwrap_or_else(|| {
            repo.attestations.push(StoredAtt {
                id: checked.id,
                sequence: 0,
                added_at_ms: now,
                envelope: checked.canonical,
                public_key: checked.public_key,
                certificate: Vec::new(),
                issuer_public_key: Vec::new(),
                witnesses: Vec::new(),
                change_ids: Vec::new(),
                subject_key: checked.subject_key,
                subject_hex: checked.subject_hex,
                predicate_type: checked.predicate_type,
                chain: [0; 32],
            });
            repo.attestations.len() - 1
        });
        let row = &mut repo.attestations[position];
        if merged.takes_certificate {
            row.certificate = checked.certificate;
            row.issuer_public_key = checked.issuer_public_key;
        }
        row.witnesses.extend(merged.witnesses);
        row.change_ids = merged.change_ids;
        if merged.new_sequence && !changed.contains(&position) {
            changed.push(position);
        }
        rows.push(position);
    }
    for position in changed {
        repo.attestation_sequence += 1;
        let row = &mut repo.attestations[position];
        row.sequence = repo.attestation_sequence;
        row.chain = att_chain(
            &repo.att_chain,
            &row.id,
            &row.witnesses,
            &row.certificate,
            &row.issuer_public_key,
            &row.change_ids,
        );
        repo.att_chain = row.chain;
    }
    let stored = rows
        .into_iter()
        .map(|position| acknowledgement(&repo.attestations[position]))
        .collect();
    data.repos.insert(repo_id, repo);
    drop(data);
    shared.bump();
    Ok(v1::PutAttestationsResponse { stored })
}

/// `ListAttestations` (ADR 0127 decision 11), paged by keyset cursor.
pub(crate) fn list_attestations(
    shared: &Shared,
    granted: &Granted,
    request: v1::ListAttestationsRequest,
) -> Result<v1::ListAttestationsResponse, Status> {
    let limit = validate_list(&request)?.limit;
    let data = shared.lock();
    let repo_id = granted.id();
    let Some(repo) = data.repos.get(repo_id) else {
        return Err(repository_not_found(&request.repository));
    };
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
    let cursor = if request.page_token.is_empty() {
        None
    } else {
        match parse(&request.page_token, fp) {
            Some(Cursor::AfterSequence(sequence)) => Some(sequence),
            _ => return Err(invalid_page_token()),
        }
    };
    let mut matching: Vec<&StoredAtt> = repo
        .attestations
        .iter()
        .filter(|stored| {
            stored.sequence > request.after_sequence
                && cursor.is_none_or(|after| stored.sequence > after)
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
    let mut attestations: Vec<v1::StoredAttestation> = Vec::new();
    let mut bytes = 0;
    for stored in matching.iter().take(limit) {
        let listed = wire_attestation(stored, &request.witness_key_ids);
        bytes += page_weight(&listed);
        if !attestations.is_empty() && bytes > MAX_BATCH_BYTES {
            break;
        }
        attestations.push(listed);
    }
    let next_page_token = match attestations.last() {
        Some(last) if attestations.len() < matching.len() => {
            make(fp, &Cursor::AfterSequence(last.sequence))
        }
        _ => String::new(),
    };
    Ok(v1::ListAttestationsResponse {
        attestations,
        next_page_token,
    })
}
