//! `PutAttestations` and `ListAttestations` (ADR 0127 decision 11).

use reef_api::store::v1;
use reef_api::store::v1::attestation_service_client::AttestationServiceClient;
use reef_evidence::witness::MAX_WITNESS_ENVELOPE;
use reef_evidence::{MAX_ENVELOPE_BYTES, Verified, provenance};
use reef_store_core::limits::{MAX_ATTESTATIONS, MAX_CHANGE_IDS, MAX_RESPONSE_WITNESSES};
use reef_store_core::names::{hash_hex, parse_change_id};

use crate::client::{Repository, count_page};
use crate::error::SyncError;

/// The most attestations one listing returns.
const MAX_LISTED_ATTESTATIONS: usize = 1_000_000;

/// An attestation to store, and the changes it belongs to.
#[derive(Clone, Debug, PartialEq)]
pub struct NewAttestation {
    /// The attestation, its envelope canonical.
    pub attestation: v1::Attestation,
    /// The change ids to link it to.
    pub change_ids: Vec<String>,
}

/// An attestation as the store holds it.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredAttestation {
    /// SHA-256 of the envelope, computed here and not taken from the store.
    pub id: String,
    /// Its place in the repository's attestation sequence.
    pub sequence: u64,
    /// The change ids it is linked to.
    pub change_ids: Vec<String>,
    /// The attestation. Nothing in it is checked here: its signatures, its
    /// witnesses and its certificate are the reader's to verify. A
    /// certificate with no `issuer_public_key` is a Sigstore bundle, which
    /// the reader must pass to
    /// [`check_sigstore_bundle`](reef_evidence::sigstore::check_sigstore_bundle);
    /// a daemon's goes to
    /// [`check_certificate`](reef_evidence::session::check_certificate) with
    /// its issuer. Either way the key it binds must be `public_key`.
    pub attestation: v1::Attestation,
}

/// Which attestations to list: each filter left empty matches everything.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AttestationQuery {
    /// Their subjects.
    pub subjects: Vec<v1::SubjectDigest>,
    /// Their predicate types.
    pub predicate_types: Vec<String>,
    /// The changes they are linked to.
    pub change_ids: Vec<String>,
    /// Their ids.
    pub ids: Vec<String>,
    /// Only those after this attestation sequence.
    pub after_sequence: u64,
    /// The witnesses to answer first.
    pub witness_key_ids: Vec<String>,
}

/// The form a store keeps `attestation`'s envelope in. `None` for an envelope
/// that neither check takes, which the store is left to refuse.
fn canonical_envelope(attestation: &v1::Attestation) -> Option<Vec<u8>> {
    let (envelope, key) = (&attestation.envelope, &attestation.public_key);
    match Verified::check(envelope, key) {
        Ok(verified) => Some(verified.canonical),
        Err(_) => provenance::check(envelope, key)
            .ok()
            .map(|checked| checked.canonical),
    }
}

fn sent_bytes(attestation: &v1::Attestation) -> usize {
    attestation.envelope.len()
        + attestation.public_key.len()
        + attestation.certificate.len()
        + attestation.issuer_public_key.len()
        + attestation
            .witnesses
            .iter()
            .map(|witness| witness.envelope.len() + witness.public_key.len())
            .sum::<usize>()
}

impl Repository {
    /// Stores `rows` and answers their ids, in the rows' order.
    ///
    /// Rows are sent in batches within the store's limits, each with its own
    /// change ids, so one call holds rows of different changes. A refused row
    /// fails its batch: [`SyncError::AttestationRefused`] names it, batches
    /// already sent stay stored, and sending a row again is harmless. A row
    /// with a change id that is not one, with more than the 64 an
    /// attestation holds, or with an envelope that is valid but not in
    /// canonical form, is [`SyncError::Invalid`] and nothing is sent. A store
    /// that answers without the change ids of a row is
    /// [`SyncError::StoreTooOld`].
    pub async fn put_attestations(
        &self,
        rows: &[NewAttestation],
    ) -> Result<Vec<String>, SyncError> {
        let max_bytes = self.limits().max_batch_bytes;
        let mut change_ids = Vec::with_capacity(rows.len());
        for (row, new) in rows.iter().enumerate() {
            if let Some(bad) = new
                .change_ids
                .iter()
                .find(|id| parse_change_id(id).is_none())
            {
                return Err(SyncError::Invalid(format!(
                    "attestation {row}: {bad:?} is no change id"
                )));
            }
            if sent_bytes(&new.attestation) > max_bytes {
                return Err(SyncError::Invalid(format!(
                    "attestation {row} is over the store's {max_bytes} bytes"
                )));
            }
            // A store keeps the canonical form and answers its id, so the id
            // of these bytes would not be the one stored.
            if canonical_envelope(&new.attestation)
                .is_some_and(|canonical| canonical != new.attestation.envelope)
            {
                return Err(SyncError::Invalid(format!(
                    "attestation {row}: its envelope is not in canonical form"
                )));
            }
            let mut own = new.change_ids.clone();
            own.sort_unstable();
            own.dedup();
            if own.len() > MAX_CHANGE_IDS {
                return Err(SyncError::Invalid(format!(
                    "attestation {row} has {} change ids; an attestation holds at most {MAX_CHANGE_IDS}",
                    own.len()
                )));
            }
            change_ids.push(v1::ChangeIdList { change_ids: own });
        }
        let mut ids = vec![String::new(); rows.len()];
        let all: Vec<usize> = (0..rows.len()).collect();
        let mut rest = all.as_slice();
        while !rest.is_empty() {
            let mut bytes = 0;
            let take = rest
                .iter()
                .take(MAX_ATTESTATIONS)
                .take_while(|&&row| {
                    bytes += sent_bytes(&rows[row].attestation);
                    bytes <= max_bytes
                })
                .count();
            let (batch, later) = rest.split_at(take);
            rest = later;
            let request = v1::PutAttestationsRequest {
                repository: self.id().to_owned(),
                attestations: batch
                    .iter()
                    .map(|&row| rows[row].attestation.clone())
                    .collect(),
                change_ids: Vec::new(),
                attestation_change_ids: batch.iter().map(|&row| change_ids[row].clone()).collect(),
            };
            self.put_batch(request, batch, &mut ids).await?;
        }
        Ok(ids)
    }

    async fn put_batch(
        &self,
        request: v1::PutAttestationsRequest,
        batch: &[usize],
        ids: &mut [String],
    ) -> Result<(), SyncError> {
        let sent: Vec<String> = request
            .attestations
            .iter()
            .map(|attestation| hash_hex(&attestation.envelope))
            .collect();
        let linked = request.attestation_change_ids.clone();
        let answer = self
            .connection()
            .unary(request, |channel, request| async move {
                AttestationServiceClient::new(channel)
                    .put_attestations(request)
                    .await
            })
            .await
            .map_err(|error| match error {
                SyncError::Refused(refusal)
                    if refusal.reason == reef_api::error::ATTESTATION_INVALID =>
                {
                    let row = refusal
                        .metadata
                        .get("index")
                        .and_then(|index| index.parse::<usize>().ok())
                        .and_then(|index| batch.get(index));
                    match row {
                        Some(&row) => SyncError::AttestationRefused {
                            row,
                            why: refusal.message,
                        },
                        None => SyncError::Refused(refusal),
                    }
                }
                error => error,
            })?;
        // The answer acknowledges: its ids are all that is read from it.
        if answer.stored.iter().map(|stored| &stored.id).ne(&sent) {
            return Err(SyncError::Protocol(
                "PutAttestations did not answer for the attestations sent".to_owned(),
            ));
        }
        // A store before revision 4 ignores the lists and answers success.
        if linked.iter().zip(&answer.stored).any(|(list, stored)| {
            list.change_ids
                .iter()
                .any(|id| !stored.change_ids.contains(id))
        }) {
            return Err(SyncError::StoreTooOld);
        }
        for (&row, id) in batch.iter().zip(sent) {
            ids[row] = id;
        }
        Ok(())
    }

    /// The attestations `query` matches, in sequence order. Their
    /// certificates come back unchecked: see
    /// [`StoredAttestation::attestation`].
    ///
    /// The listing is read whole: one of more than 1,000,000 attestations or
    /// 256 MiB fails and returns nothing. A caller with a long history keeps
    /// the last sequence it has and asks again with `query.after_sequence`.
    /// This method cannot stop part way, so what follows that sequence must
    /// itself be within the caps.
    pub async fn list_attestations(
        &self,
        query: AttestationQuery,
    ) -> Result<Vec<StoredAttestation>, SyncError> {
        let broken = |what: &str| SyncError::Protocol(format!("a listed attestation {what}"));
        let asked = query.ids.clone();
        let mut last = query.after_sequence;
        let mut request = v1::ListAttestationsRequest {
            repository: self.id().to_owned(),
            subjects: query.subjects,
            predicate_types: query.predicate_types,
            change_ids: query.change_ids,
            ids: query.ids,
            after_sequence: query.after_sequence,
            page_size: 1000,
            page_token: String::new(),
            witness_key_ids: query.witness_key_ids,
        };
        let mut found = Vec::new();
        let mut held = 0;
        loop {
            let answer = self
                .connection()
                .unary(request.clone(), |channel, request| async move {
                    AttestationServiceClient::new(channel)
                        .list_attestations(request)
                        .await
                })
                .await?;
            count_page(&mut held, &answer)?;
            let empty = answer.attestations.is_empty();
            for stored in answer.attestations {
                let attestation = stored.attestation.ok_or_else(|| broken("is missing"))?;
                if attestation.envelope.len() > MAX_ENVELOPE_BYTES
                    || attestation.witnesses.len() > MAX_RESPONSE_WITNESSES
                    || attestation
                        .witnesses
                        .iter()
                        .any(|witness| witness.envelope.len() > MAX_WITNESS_ENVELOPE)
                {
                    return Err(broken("is over the protocol's limits"));
                }
                // Refused one by one, so that a list of empty ids cannot hold
                // far more memory than the bytes that carried it.
                if stored
                    .change_ids
                    .iter()
                    .any(|id| parse_change_id(id).is_none())
                {
                    return Err(broken("is linked to what is no change id"));
                }
                if stored.sequence <= last {
                    return Err(broken("is out of sequence"));
                }
                last = stored.sequence;
                let id = hash_hex(&attestation.envelope);
                if !asked.is_empty() && !asked.contains(&id) {
                    return Err(broken("was not asked for"));
                }
                found.push(StoredAttestation {
                    id,
                    sequence: stored.sequence,
                    change_ids: stored.change_ids,
                    attestation,
                });
            }
            if answer.next_page_token.is_empty() {
                return Ok(found);
            }
            if empty || found.len() >= MAX_LISTED_ATTESTATIONS {
                return Err(SyncError::Protocol(
                    "the listing of attestations does not end".to_owned(),
                ));
            }
            request.page_token = answer.next_page_token;
        }
    }
}
