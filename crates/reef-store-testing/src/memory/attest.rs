//! Attestations over `reef.store.v1` (ADR 0127 decision 11), driving
//! `reef-store-core`: evidence, provenance and their witnesses, verified with
//! `reef-evidence` and never re-encoded.

use reef_api::store::v1;
use reef_store_core::attest::{
    Existing, att_chain, merge, response_witnesses, validate_list, validate_put,
};
use reef_store_core::errors::{invalid_page_token, repository_not_found};
use reef_store_core::limits::MAX_BATCH_BYTES;
use reef_store_core::tokens::{Cursor, fingerprint, make, parse};
use tonic::Status;

use crate::memory::objects::{now_ms, ts};
use crate::memory::{Shared, StoredAtt, resolved_repo};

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
    let validated = validate_put(&request, &shared.trusted_root)?;
    let mut data = shared.lock();
    let repo_id = resolved_repo(&data, &request.repository)?;
    let now = now_ms(data.clock_offset);
    let Some(mut repo) = data.repos.get(&repo_id).cloned() else {
        return Err(repository_not_found(&request.repository));
    };
    let mut responses = Vec::with_capacity(validated.len());
    for (index, checked) in validated.into_iter().enumerate() {
        if let Some(position) = repo.attestations.iter().position(|a| a.id == checked.id) {
            let existing_entry = repo.attestations[position].clone();
            let existing = Existing {
                key_ids: existing_entry
                    .witnesses
                    .iter()
                    .map(|witness| witness.key_id.clone())
                    .collect(),
                change_ids: existing_entry.change_ids.iter().cloned().collect(),
            };
            let merged = merge(index, Some(&existing), &checked, &request.change_ids)?;
            let mut updated = existing_entry;
            // Keep the stored order of links the row already held.
            let mut ordered = updated.change_ids.clone();
            for change_id in merged.change_ids {
                if !ordered.contains(&change_id) {
                    ordered.push(change_id);
                }
            }
            updated.change_ids = ordered;
            if merged.new_sequence {
                updated.witnesses.extend(merged.witnesses);
                let sequence = repo.attestation_sequence + 1;
                repo.attestation_sequence = sequence;
                updated.sequence = sequence;
                let key_ids: Vec<String> = updated
                    .witnesses
                    .iter()
                    .map(|witness| witness.key_id.clone())
                    .collect();
                let chain = att_chain(&repo.att_chain, &updated.id, &key_ids);
                repo.att_chain = chain;
                updated.chain = chain;
            }
            responses.push(wire_attestation(&updated, &[]));
            repo.attestations[position] = updated;
        } else {
            let merged = merge(index, None, &checked, &request.change_ids)?;
            let sequence = repo.attestation_sequence + 1;
            repo.attestation_sequence = sequence;
            let key_ids: Vec<String> = merged
                .witnesses
                .iter()
                .map(|witness| witness.key_id.clone())
                .collect();
            let chain = att_chain(&repo.att_chain, &checked.id, &key_ids);
            repo.att_chain = chain;
            let stored = StoredAtt {
                id: checked.id,
                sequence,
                added_at_ms: now,
                envelope: checked.canonical,
                public_key: checked.public_key,
                certificate: checked.certificate,
                issuer_public_key: checked.issuer_public_key,
                witnesses: merged.witnesses,
                change_ids: merged.change_ids,
                subject_key: checked.subject_key,
                subject_hex: checked.subject_hex,
                predicate_type: checked.predicate_type,
                chain,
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

/// `ListAttestations` (ADR 0127 decision 11), paged by keyset cursor.
pub(crate) fn list_attestations(
    shared: &Shared,
    request: v1::ListAttestationsRequest,
) -> Result<v1::ListAttestationsResponse, Status> {
    let limit = validate_list(&request)?.limit;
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
    let mut chosen: Vec<&StoredAtt> = Vec::new();
    let mut bytes = 0usize;
    let mut end = 0usize;
    for (index, stored) in matching.iter().enumerate() {
        if chosen.len() >= limit {
            break;
        }
        let size = stored_bytes(stored);
        if !chosen.is_empty() && bytes + size > MAX_BATCH_BYTES {
            break;
        }
        bytes += size;
        chosen.push(stored);
        end = index + 1;
    }
    let attestations = chosen
        .iter()
        .map(|stored| wire_attestation(stored, &request.witness_key_ids))
        .collect();
    let next_page_token = if end < matching.len() {
        chosen.last().map_or_else(String::new, |stored| {
            make(fp, &Cursor::AfterSequence(stored.sequence))
        })
    } else {
        String::new()
    };
    Ok(v1::ListAttestationsResponse {
        attestations,
        next_page_token,
    })
}
