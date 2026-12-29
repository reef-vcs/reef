//! The `witness_caps` and `provenance_subjects` cases (ADR 0127 decision
//! 11).

use reef_api::store::v1;
use reef_evidence::provenance::CommitDigest;

use crate::conformance::fixtures;
use crate::conformance::limits;
use crate::conformance::suite::{CaseError, Suite, ensure, expect_error, need, ok};

/// `witness_caps`: one witness per key id, at most 16, four per response
/// with `witness_key_ids` first, and a new sequence when a witness arrives.
pub(crate) async fn witness_caps(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("witnesses", "").await?;
    let write = &suite.tokens.write;
    let read = &suite.tokens.read;
    let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let signer = fixtures::key(40);
    let (id, base) = fixtures::evidence_attestation(&signer, tree, "witness caps");
    let keys: Vec<reef_evidence::SigningKey> = (0u8..17).map(|n| fixtures::key(100 + n)).collect();
    let put = |att: v1::Attestation| {
        let repository = repo.id.clone();
        async move {
            suite
                .put_attestations(
                    write,
                    v1::PutAttestationsRequest {
                        repository,
                        attestations: vec![att],
                        change_ids: Vec::new(),
                    },
                )
                .await
        }
    };

    // One witness kept per key id: two witnesses under the first key keep
    // one.
    let mut att = base.clone();
    att.witnesses = vec![
        fixtures::witness(&id, 1_700_000_000_000, &keys[0]),
        fixtures::witness(&id, 1_700_000_010_000, &keys[0]),
    ];
    let first = ok("PutAttestations with one key twice", put(att).await)?;
    ensure(
        first.stored.len() == 1,
        "PutAttestations answered the wrong count",
    )?;
    let first_sequence = first.stored[0].sequence;
    let returned = first.stored[0]
        .attestation
        .as_ref()
        .map_or(&[][..], |att| att.witnesses.as_slice());
    ensure(
        returned.len() == 1,
        format!("two witnesses under one key kept {}", returned.len()),
    )?;
    let mut att = base.clone();
    att.witnesses = vec![fixtures::witness(&id, 1_700_000_020_000, &keys[0])];
    let same = ok("PutAttestations with the same key again", put(att).await)?;
    ensure(
        same.stored[0].sequence == first_sequence,
        "a duplicate key id gave a new sequence",
    )?;

    // A new key id gives a new sequence.
    let mut att = base.clone();
    att.witnesses = vec![fixtures::witness(&id, 1_700_000_030_000, &keys[1])];
    let second = ok("PutAttestations gaining a witness", put(att).await)?;
    let second_sequence = second.stored[0].sequence;
    ensure(
        second_sequence > first_sequence,
        format!("a gained witness kept sequence {second_sequence}"),
    )?;
    let listed = ok(
        "ListAttestations after sequence",
        suite
            .list_attestations(
                read,
                v1::ListAttestationsRequest {
                    repository: repo.id.clone(),
                    after_sequence: first_sequence,
                    ..Default::default()
                },
            )
            .await,
    )?;
    ensure(
        listed.attestations.len() == 1 && listed.attestations[0].sequence == second_sequence,
        format!(
            "ListAttestations after the old sequence: {:?}",
            listed.attestations
        ),
    )?;
    let repository = need(
        suite
            .get_repository(read, &repo.id)
            .await
            .ok()
            .and_then(|r| r.repository),
        "GetRepository returned no repository",
    )?;
    ensure(
        repository.attestation_sequence == second_sequence,
        format!(
            "attestation_sequence is {}, not {second_sequence}",
            repository.attestation_sequence
        ),
    )?;

    // Up to 16 distinct keys are kept.
    let mut att = base.clone();
    att.witnesses = (2..limits::MAX_WITNESSES)
        .map(|index| {
            fixtures::witness(
                &id,
                1_700_000_100_000 + i64::try_from(index).unwrap_or_default(),
                &keys[index],
            )
        })
        .collect();
    let full = ok("PutAttestations up to 16 witnesses", put(att).await)?;
    let full_sequence = full.stored[0].sequence;
    ensure(
        full_sequence > second_sequence,
        "the 16 witnesses gave no new sequence",
    )?;
    let returned = full.stored[0]
        .attestation
        .as_ref()
        .map_or(&[][..], |att| att.witnesses.as_slice());
    ensure(
        returned.len() == limits::MAX_RESPONSE_WITNESSES,
        format!(
            "a response carried {} witnesses, not {}",
            returned.len(),
            limits::MAX_RESPONSE_WITNESSES
        ),
    )?;
    ensure(
        returned[0].public_key == keys[0].public_key().spki(),
        "the response did not put the earliest witness first",
    )?;

    // A 17th key is ATTESTATION_INVALID, why witnesses.
    let mut att = base.clone();
    att.witnesses = vec![fixtures::witness(
        &id,
        1_700_000_200_000,
        &keys[limits::MAX_WITNESSES],
    )];
    let detail = expect_error(
        "PutAttestations with a 17th key",
        put(att).await,
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reef_api::error::ATTESTATION_INVALID,
    )?;
    ensure(
        detail.metadata.get("why").map(String::as_str) == Some("witnesses"),
        format!("a 17th key's why is {:?}", detail.metadata.get("why")),
    )?;
    let listed = ok(
        "ListAttestations after the 17th key",
        suite
            .list_attestations(
                read,
                v1::ListAttestationsRequest {
                    repository: repo.id.clone(),
                    ids: vec![id.clone()],
                    ..Default::default()
                },
            )
            .await,
    )?;
    ensure(
        listed.attestations.len() == 1 && listed.attestations[0].sequence == full_sequence,
        "a refused 17th key changed the stored attestation",
    )?;

    // A fresh attestation with 17 witnesses in one call is refused too.
    let (other_id, other) = fixtures::evidence_attestation(&signer, tree, "seventeen at once");
    let mut other = other;
    other.witnesses = (0..=limits::MAX_WITNESSES)
        .map(|index| {
            fixtures::witness(
                &other_id,
                1_700_000_300_000 + i64::try_from(index).unwrap_or_default(),
                &keys[index],
            )
        })
        .collect();
    let detail = expect_error(
        "PutAttestations of a new attestation with 17 witnesses",
        put(other).await,
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reef_api::error::ATTESTATION_INVALID,
    )?;
    ensure(
        detail.metadata.get("why").map(String::as_str) == Some("witnesses"),
        format!(
            "a fresh 17-witness attestation's why is {:?}",
            detail.metadata.get("why")
        ),
    )?;

    // `witness_key_ids` come first in the response, then the earliest.
    let preferred = vec![
        keys[limits::MAX_WITNESSES].public_key().id().to_string(),
        keys[1].public_key().id().to_string(),
    ];
    let listed = ok(
        "ListAttestations with witness_key_ids",
        suite
            .list_attestations(
                read,
                v1::ListAttestationsRequest {
                    repository: repo.id.clone(),
                    ids: vec![id.clone()],
                    witness_key_ids: preferred,
                    ..Default::default()
                },
            )
            .await,
    )?;
    let returned = listed.attestations[0]
        .attestation
        .as_ref()
        .map_or(&[][..], |att| att.witnesses.as_slice());
    ensure(
        returned.len() == limits::MAX_RESPONSE_WITNESSES,
        format!(
            "a response carried {} witnesses, not {}",
            returned.len(),
            limits::MAX_RESPONSE_WITNESSES
        ),
    )?;
    // Key 16 is not stored (it was refused), so the stored key 2 is first
    // here, followed by the earliest stored keys.
    ensure(
        returned[0].public_key == keys[1].public_key().spki(),
        "witness_key_ids did not put the stored preferred key first",
    )?;
    ensure(
        returned[1].public_key == keys[0].public_key().spki(),
        "the earliest stored witness did not follow the preferred one",
    )?;
    Ok(())
}

/// `provenance_subjects`: a provenance record is found by its commit under
/// its own digest key, `gitCommit` or `reefCommit`, and not under the other,
/// even when the two ids are the same digits (ADR 0128 decision 16).
pub(crate) async fn provenance_subjects(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("provenance", "").await?;
    let signer = fixtures::key(41);
    let hex = "ab".repeat(32);
    let commits = [
        CommitDigest::git(&hex).expect("a SHA-256 git id"),
        CommitDigest::reef(&hex).expect("a Reef id"),
    ];
    let attestations: Vec<v1::Attestation> = commits
        .iter()
        .map(|commit| fixtures::provenance_attestation(&signer, commit.clone()))
        .collect();
    let stored = ok(
        "PutAttestations with provenance",
        suite
            .put_attestations(
                &suite.tokens.write,
                v1::PutAttestationsRequest {
                    repository: repo.id.clone(),
                    attestations: attestations.clone(),
                    change_ids: Vec::new(),
                },
            )
            .await,
    )?;
    ensure(
        stored.stored.len() == 2,
        "PutAttestations answered the wrong count",
    )?;
    for (commit, attestation) in commits.iter().zip(&attestations) {
        let listed = ok(
            "ListAttestations by a commit subject",
            suite
                .list_attestations(
                    &suite.tokens.read,
                    v1::ListAttestationsRequest {
                        repository: repo.id.clone(),
                        subjects: vec![v1::SubjectDigest {
                            key: commit.key().to_owned(),
                            hex: hex.clone(),
                        }],
                        ..v1::ListAttestationsRequest::default()
                    },
                )
                .await,
        )?;
        let envelopes: Vec<&[u8]> = listed
            .attestations
            .iter()
            .filter_map(|stored| stored.attestation.as_ref())
            .map(|attestation| attestation.envelope.as_slice())
            .collect();
        ensure(
            envelopes == [attestation.envelope.as_slice()],
            format!(
                "the {} subject matched {} attestations, not its own",
                commit.key(),
                envelopes.len()
            ),
        )?;
    }
    Ok(())
}
