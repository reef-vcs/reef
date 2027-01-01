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
                        attestation_change_ids: Vec::new(),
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
    let held = need(
        by_id(suite, &repo.id, &id).await?.pop(),
        "the attestation is not listed",
    )?;
    let returned = witnesses(&held);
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
    let held = need(
        by_id(suite, &repo.id, &id).await?.pop(),
        "the attestation is not listed",
    )?;
    let returned = witnesses(&held);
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
    link_caps(suite).await?;
    acknowledged_form(suite).await?;
    late_certificate(suite).await?;
    another_certificate(suite).await?;
    late_links(suite).await?;
    one_sequence_per_put(suite).await?;
    listing_across_puts(suite).await
}

/// The witnesses a listed attestation carries.
fn witnesses(stored: &v1::StoredAttestation) -> &[v1::Witness] {
    stored
        .attestation
        .as_ref()
        .map_or(&[][..], |att| att.witnesses.as_slice())
}

/// What a listing by `id` answers.
async fn by_id(
    suite: &Suite,
    repo: &str,
    id: &str,
) -> Result<Vec<v1::StoredAttestation>, CaseError> {
    let listed = ok(
        "ListAttestations by id",
        suite
            .list_attestations(
                &suite.tokens.read,
                v1::ListAttestationsRequest {
                    repository: repo.to_owned(),
                    ids: vec![id.to_owned()],
                    ..Default::default()
                },
            )
            .await,
    )?;
    Ok(listed.attestations)
}

/// An attestation holds at most 64 change ids, counted after a put's ids are
/// merged with the stored ones, duplicates once; and a put answers without
/// attestations (`witness_caps`).
async fn link_caps(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("links", "").await?;
    let signer = fixtures::key(42);
    let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let (id, held) = fixtures::evidence_attestation(&signer, tree, "holds links");
    let (other_id, other) = fixtures::evidence_attestation(&signer, tree, "holds none");
    let ids = fixtures::change_ids(limits::MAX_CHANGE_IDS + 1);
    let (full, one_more) = ids.split_at(limits::MAX_CHANGE_IDS);
    let put = |attestations: Vec<v1::Attestation>, change_ids: Vec<String>| {
        let repository = repo.id.clone();
        async move {
            suite
                .put_attestations(
                    &suite.tokens.write,
                    v1::PutAttestationsRequest {
                        attestation_change_ids: Vec::new(),
                        repository,
                        attestations,
                        change_ids,
                    },
                )
                .await
        }
    };
    let over =
        |what: &str, result: Result<v1::PutAttestationsResponse, tonic::Status>, index: &str| {
            let detail = expect_error(
                what,
                result,
                tonic::Code::InvalidArgument,
                reef_api::v1::ErrorKind::InvalidArgument,
                reef_api::error::ATTESTATION_INVALID,
            )?;
            ensure(
                detail.metadata.get("why").map(String::as_str) == Some("change_ids")
                    && detail.metadata.get("index").map(String::as_str) == Some(index),
                format!("{what}: metadata is {:?}", detail.metadata),
            )
        };

    over(
        "PutAttestations with 65 change ids",
        put(vec![held.clone()], ids.clone()).await,
        "0",
    )?;
    ensure(
        by_id(suite, &repo.id, &id).await?.is_empty(),
        "a refused 65th change id stored the attestation",
    )?;

    let mut twice = full.to_vec();
    twice.push(full[0].clone());
    let first = ok(
        "PutAttestations with 64 change ids, one of them twice",
        put(vec![held.clone()], twice).await,
    )?;
    ensure(
        first.stored.len() == 1
            && first.stored[0].id == id
            && first.stored[0].change_ids == full
            && first.stored[0].added_at.is_some(),
        format!("PutAttestations acknowledged {:?}", first.stored),
    )?;
    ensure(
        first.stored[0].attestation.is_none(),
        "a PutAttestationsResponse carries an attestation",
    )?;
    let again = ok(
        "PutAttestations of the same 64 change ids again",
        put(vec![held.clone()], full.to_vec()).await,
    )?;
    ensure(
        again.stored.len() == 1
            && again.stored[0].attestation.is_none()
            && again.stored[0].change_ids == full,
        format!(
            "PutAttestations of a stored attestation acknowledged {:?}",
            again.stored
        ),
    )?;

    over(
        "PutAttestations adding a 65th change id",
        put(vec![other, held], one_more.to_vec()).await,
        "1",
    )?;
    ensure(
        by_id(suite, &repo.id, &other_id).await?.is_empty(),
        "a refused call stored the attestation beside the full one",
    )?;
    let kept = by_id(suite, &repo.id, &id).await?;
    ensure(
        kept.len() == 1 && kept[0].change_ids == full,
        "a refused 65th change id changed the stored attestation",
    )
}

/// An envelope that is valid and not in canonical form is acknowledged under
/// the id of the form stored, when it is new and when it is held
/// (`witness_caps`).
async fn acknowledged_form(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("spelling", "").await?;
    let signer = fixtures::key(43);
    let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let (id, mut spelled) = fixtures::evidence_attestation(&signer, tree, "spelled");
    spelled.envelope.insert(0, b' ');
    for what in ["a new", "a stored"] {
        let answer = ok(
            "PutAttestations of an envelope not in canonical form",
            suite
                .put_attestations(
                    &suite.tokens.write,
                    v1::PutAttestationsRequest {
                        attestation_change_ids: Vec::new(),
                        repository: repo.id.clone(),
                        attestations: vec![spelled.clone()],
                        change_ids: Vec::new(),
                    },
                )
                .await,
        )?;
        let acknowledged: Vec<&str> = answer.stored.iter().map(|s| s.id.as_str()).collect();
        ensure(
            acknowledged == [id.as_str()],
            format!("{what} envelope not in canonical form was acknowledged as {acknowledged:?}"),
        )?;
    }
    ensure(
        by_id(suite, &repo.id, &id).await?.len() == 1,
        "the acknowledged id does not list the attestation",
    )
}

const TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// `attestation` with a certificate for `signer` issued by `authority`.
fn certified(
    attestation: &v1::Attestation,
    signer: &reef_evidence::SigningKey,
    authority: &reef_evidence::SigningKey,
) -> v1::Attestation {
    v1::Attestation {
        certificate: fixtures::certificate(signer, authority),
        issuer_public_key: authority.public_key().spki().to_vec(),
        ..attestation.clone()
    }
}

/// One `PutAttestations` that must succeed.
async fn put_ok(
    suite: &Suite,
    repo: &str,
    attestations: &[&v1::Attestation],
    change_ids: &[String],
) -> Result<Vec<v1::StoredAttestation>, CaseError> {
    let answer = ok(
        "PutAttestations",
        suite
            .put_attestations(
                &suite.tokens.write,
                v1::PutAttestationsRequest {
                    attestation_change_ids: Vec::new(),
                    repository: repo.to_owned(),
                    attestations: attestations.iter().copied().cloned().collect(),
                    change_ids: change_ids.to_vec(),
                },
            )
            .await,
    )?;
    ensure(
        answer.stored.len() == attestations.len(),
        "PutAttestations answered the wrong count",
    )?;
    Ok(answer.stored)
}

/// What a listing after `after_sequence` answers.
async fn listed_after(
    suite: &Suite,
    repo: &str,
    after_sequence: u64,
) -> Result<Vec<v1::StoredAttestation>, CaseError> {
    let listed = ok(
        "ListAttestations after sequence",
        suite
            .list_attestations(
                &suite.tokens.read,
                v1::ListAttestationsRequest {
                    repository: repo.to_owned(),
                    after_sequence,
                    ..Default::default()
                },
            )
            .await,
    )?;
    Ok(listed.attestations)
}

/// The repository's newest attestation sequence.
async fn newest(suite: &Suite, repo: &str) -> Result<u64, CaseError> {
    let answer = ok(
        "GetRepository",
        suite.get_repository(&suite.tokens.read, repo).await,
    )?;
    Ok(need(answer.repository, "GetRepository returned no repository")?.attestation_sequence)
}

/// A certificate sent for an attestation held without one is kept, under a
/// new sequence, and sending it again changes nothing (`witness_caps`).
async fn late_certificate(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("late-certificate", "").await?.id;
    let (signer, authority) = (fixtures::key(45), fixtures::key(46));
    let (id, bare) = fixtures::evidence_attestation(&signer, TREE, "certified late");
    let first = put_ok(suite, &repo, &[&bare], &[]).await?[0].sequence;
    let with_certificate = certified(&bare, &signer, &authority);
    let second = put_ok(suite, &repo, &[&with_certificate], &[]).await?;
    ensure(
        second[0].sequence > first,
        format!("a certificate that arrived later kept sequence {first}"),
    )?;
    let listed = listed_after(suite, &repo, first).await?;
    ensure(
        listed.len() == 1
            && listed[0].id == id
            && listed[0].attestation.as_ref() == Some(&with_certificate),
        "a late certificate is not listed",
    )?;

    // A client that lost an answer sends the put again.
    for again in [&with_certificate, &bare, &with_certificate] {
        let answer = put_ok(suite, &repo, &[again], &[]).await?;
        ensure(
            answer == second,
            format!("a put that adds nothing answered {answer:?}, not {second:?}"),
        )?;
    }
    ensure(
        newest(suite, &repo).await? == second[0].sequence,
        "a put that adds nothing moved the attestation sequence",
    )?;
    let kept = by_id(suite, &repo, &id).await?;
    ensure(
        kept.len() == 1 && kept[0].attestation.as_ref() == Some(&with_certificate),
        "a put without the certificate dropped it",
    )
}

/// Another certificate than the one held, from the same issuer too, refuses the
/// whole call with `certificate_held`, also between two entries of one call,
/// and the call without it succeeds; the same certificate spelled otherwise
/// is the same one, listed in canonical form (`witness_caps`).
async fn another_certificate(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("another-certificate", "").await?.id;
    let (signer, authority) = (fixtures::key(52), fixtures::key(53));
    let other_authority = fixtures::key(54);
    let witness_key = fixtures::key(161);
    let ids = fixtures::change_ids(1);
    let (id, bare) = fixtures::evidence_attestation(&signer, TREE, "certified twice");
    let held = certified(&bare, &signer, &authority);
    let mut spelled = held.clone();
    spelled.certificate.insert(0, b' ');
    let first = put_ok(suite, &repo, &[&spelled], &[]).await?;
    ensure(
        by_id(suite, &repo, &id).await?[0].attestation.as_ref() == Some(&held),
        "a certificate not in canonical form is not listed in it",
    )?;
    for again in [&held, &spelled] {
        ensure(
            put_ok(suite, &repo, &[again], &[]).await? == first,
            "the same certificate again changed the attestation",
        )?;
    }

    let (beside_id, beside) = fixtures::evidence_attestation(&signer, TREE, "beside another");
    let mut other = certified(&bare, &signer, &other_authority);
    other.witnesses = vec![fixtures::witness(&id, 1_700_000_000_000, &witness_key)];
    let before = newest(suite, &repo).await?;
    certificate_held(suite, &repo, &[&beside, &other], &ids, "1").await?;
    ensure(
        by_id(suite, &repo, &beside_id).await?.is_empty()
            && newest(suite, &repo).await? == before
            && by_id(suite, &repo, &id).await?[0].attestation.as_ref() == Some(&held),
        "a call with another certificate stored something",
    )?;
    let reissued = v1::Attestation {
        certificate: fixtures::reissued_certificate(&signer, &authority),
        ..held.clone()
    };
    certificate_held(suite, &repo, &[&reissued], &[], "0").await?;
    let without = v1::Attestation {
        certificate: Vec::new(),
        issuer_public_key: Vec::new(),
        ..other
    };
    let answers = put_ok(suite, &repo, &[&beside, &without], &ids).await?;
    let listed = by_id(suite, &repo, &id).await?;
    ensure(
        answers[1].change_ids == ids
            && listed[0].attestation.as_ref()
                == Some(&v1::Attestation {
                    witnesses: without.witnesses.clone(),
                    ..held.clone()
                }),
        "the refused call without its certificate did not add its witness and change id",
    )?;

    // Two entries of one call that disagree, for one not yet held.
    let (new_id, new) = fixtures::evidence_attestation(&signer, TREE, "disagreeing entries");
    let one = certified(&new, &signer, &authority);
    let two = certified(&new, &signer, &other_authority);
    certificate_held(suite, &repo, &[&one, &two], &[], "1").await?;
    ensure(
        by_id(suite, &repo, &new_id).await?.is_empty(),
        "two certificates for one attestation in one call stored it",
    )
}

/// A call refused with why `certificate_held` at entry `index`.
async fn certificate_held(
    suite: &Suite,
    repo: &str,
    attestations: &[&v1::Attestation],
    change_ids: &[String],
    index: &str,
) -> Result<(), CaseError> {
    let detail = expect_error(
        "PutAttestations with another certificate",
        suite
            .put_attestations(
                &suite.tokens.write,
                v1::PutAttestationsRequest {
                    attestation_change_ids: Vec::new(),
                    repository: repo.to_owned(),
                    attestations: attestations.iter().copied().cloned().collect(),
                    change_ids: change_ids.to_vec(),
                },
            )
            .await,
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reef_api::error::ATTESTATION_INVALID,
    )?;
    ensure(
        detail.metadata.get("why").map(String::as_str) == Some("certificate_held")
            && detail.metadata.get("index").map(String::as_str) == Some(index),
        format!("another certificate's metadata is {:?}", detail.metadata),
    )
}

/// Change ids that a put adds give a new sequence, so a listing from the last
/// one finds them, and sending them again changes nothing (`witness_caps`).
async fn late_links(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("late-links", "").await?.id;
    let signer = fixtures::key(47);
    let (id, att) = fixtures::evidence_attestation(&signer, TREE, "linked late");
    let ids = fixtures::change_ids(2);
    let first = put_ok(suite, &repo, &[&att], &ids[..1]).await?[0].sequence;
    let second = put_ok(suite, &repo, &[&att], &ids).await?;
    ensure(
        second[0].sequence > first,
        format!("a change id that arrived later kept sequence {first}"),
    )?;
    let listed = listed_after(suite, &repo, first).await?;
    ensure(
        listed.len() == 1 && listed[0].id == id && listed[0].change_ids == ids,
        format!("a late change id is not listed: {listed:?}"),
    )?;
    for again in [&ids[..], &ids[..1], &[], &ids[1..]] {
        let answer = put_ok(suite, &repo, &[&att], again).await?;
        ensure(
            answer == second,
            format!("a put that adds no change id answered {answer:?}, not {second:?}"),
        )?;
    }
    ensure(
        newest(suite, &repo).await? == second[0].sequence,
        "a put that adds no change id moved the attestation sequence",
    )
}

/// A put gives an attestation one new sequence whatever it adds and however
/// often it names it, and a refused batch adds nothing (`witness_caps`).
async fn one_sequence_per_put(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("one-sequence", "").await?.id;
    let (signer, authority) = (fixtures::key(48), fixtures::key(49));
    let witness_key = fixtures::key(160);
    let ids = fixtures::change_ids(limits::MAX_CHANGE_IDS + 1);
    let witnessed = |id: &str, att: &v1::Attestation| v1::Attestation {
        witnesses: vec![fixtures::witness(id, 1_700_000_000_000, &witness_key)],
        ..att.clone()
    };

    let (id, bare) = fixtures::evidence_attestation(&signer, TREE, "everything at once");
    let before = put_ok(suite, &repo, &[&bare], &[]).await?[0].sequence;
    let everything = witnessed(&id, &certified(&bare, &signer, &authority));
    let after = put_ok(suite, &repo, &[&everything], &ids[..1]).await?[0].sequence;
    ensure(
        after == before + 1 && newest(suite, &repo).await? == after,
        format!("a certificate, a witness and a change id together moved {before} to {after}"),
    )?;

    let (id, bare) = fixtures::evidence_attestation(&signer, TREE, "twice in one batch");
    let before = put_ok(suite, &repo, &[&bare], &[]).await?[0].sequence;
    let twice = [
        &witnessed(&id, &bare),
        &certified(&bare, &signer, &authority),
    ];
    let answers = put_ok(suite, &repo, &twice, &ids[..1]).await?;
    ensure(
        answers[0] == answers[1]
            && answers[0].sequence == before + 1
            && newest(suite, &repo).await? == before + 1,
        format!("one attestation twice in a put, after {before}, answered {answers:?}"),
    )?;
    let held = by_id(suite, &repo, &id).await?;
    ensure(
        held.len() == 1
            && held[0].attestation.as_ref()
                == Some(&witnessed(&id, &certified(&bare, &signer, &authority))),
        "one attestation twice in a put does not hold what both entries brought",
    )?;

    let (full_id, full) = fixtures::evidence_attestation(&signer, TREE, "full of links");
    put_ok(suite, &repo, &[&full], &ids[..limits::MAX_CHANGE_IDS]).await?;
    let (bare_id, bare) = fixtures::evidence_attestation(&signer, TREE, "beside a refused one");
    put_ok(suite, &repo, &[&bare], &[]).await?;
    let held = by_id(suite, &repo, &bare_id).await?;
    let before = newest(suite, &repo).await?;
    let detail = expect_error(
        "PutAttestations adding a certificate beside a 65th change id",
        suite
            .put_attestations(
                &suite.tokens.write,
                v1::PutAttestationsRequest {
                    repository: repo.clone(),
                    attestations: vec![certified(&bare, &signer, &authority), full],
                    change_ids: ids[limits::MAX_CHANGE_IDS..].to_vec(),
                    attestation_change_ids: Vec::new(),
                },
            )
            .await,
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reef_api::error::ATTESTATION_INVALID,
    )?;
    ensure(
        detail.metadata.get("index").map(String::as_str) == Some("1"),
        format!(
            "the refusal of {full_id} has metadata {:?}",
            detail.metadata
        ),
    )?;
    ensure(
        by_id(suite, &repo, &bare_id).await? == held && newest(suite, &repo).await? == before,
        "a refused batch changed an attestation beside the refused one",
    )
}

/// A listing from a sequence, one attestation per page, while puts give listed
/// and unlisted attestations new sequences: each is seen as it now is
/// (`witness_caps`).
async fn listing_across_puts(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("paged-across-puts", "").await?.id;
    let (signer, authority) = (fixtures::key(50), fixtures::key(51));
    let ids = fixtures::change_ids(1);
    let rows: Vec<(String, v1::Attestation)> = ["start", "a", "b", "c"]
        .iter()
        .map(|target| fixtures::evidence_attestation(&signer, TREE, target))
        .collect();
    let mut start = 0;
    for (index, (_, att)) in rows.iter().enumerate() {
        let sequence = put_ok(suite, &repo, &[att], &[]).await?[0].sequence;
        if index == 0 {
            start = sequence;
        }
    }
    let mut request = v1::ListAttestationsRequest {
        repository: repo.clone(),
        after_sequence: start,
        page_size: 1,
        ..Default::default()
    };
    let mut seen = Vec::new();
    loop {
        let page = ok(
            "ListAttestations one per page",
            suite
                .list_attestations(&suite.tokens.read, request.clone())
                .await,
        )?;
        seen.extend(page.attestations);
        if seen.len() == 1 && request.page_token.is_empty() {
            // `a` is listed and `b` is not.
            put_ok(suite, &repo, &[&rows[1].1], &ids).await?;
            put_ok(
                suite,
                &repo,
                &[&certified(&rows[2].1, &signer, &authority)],
                &[],
            )
            .await?;
        }
        if page.next_page_token.is_empty() {
            break;
        }
        ensure(seen.len() < 8, "the listing does not end")?;
        request.page_token = page.next_page_token;
    }
    let got: Vec<&str> = seen.iter().map(|stored| stored.id.as_str()).collect();
    let [_, a, b, c] = [0, 1, 2, 3].map(|row: usize| rows[row].0.as_str());
    ensure(
        got == [a, c, a, b],
        format!("a listing across puts saw {got:?}, not a, c, a, b"),
    )?;
    ensure(
        seen[2].change_ids == ids
            && seen[3]
                .attestation
                .as_ref()
                .is_some_and(|att| !att.certificate.is_empty()),
        "a listing across puts did not see what they added",
    )
}

/// Rows that hold a certificate, four witnesses and 64 change ids are listed
/// in pages cut by their whole encoding (`messages_fit`).
pub(crate) async fn large_listing_fits(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("large-listing", "").await?;
    let signer = fixtures::key(43);
    let authority = fixtures::key(44);
    let certificate = fixtures::certificate(&signer, &authority);
    let keys: Vec<reef_evidence::SigningKey> = (0u8..4).map(|n| fixtures::key(140 + n)).collect();
    let change_ids = fixtures::change_ids(limits::MAX_CHANGE_IDS);
    let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

    // 800 rows of about 6 KiB encoded, over 4 MiB together.
    let mut written = Vec::new();
    for call in 0..16 {
        let attestations = (0..limits::MAX_ATTESTATIONS)
            .map(|row| {
                let (id, mut att) =
                    fixtures::evidence_attestation(&signer, tree, &format!("listed {call}-{row}"));
                att.certificate.clone_from(&certificate);
                att.issuer_public_key = authority.public_key().spki().to_vec();
                att.witnesses = keys
                    .iter()
                    .map(|key| fixtures::witness(&id, 1_700_000_000_000, key))
                    .collect();
                written.push(id);
                att
            })
            .collect();
        ok(
            "PutAttestations with certificates and witnesses",
            suite
                .put_attestations(
                    &suite.tokens.write,
                    v1::PutAttestationsRequest {
                        attestation_change_ids: Vec::new(),
                        repository: repo.id.clone(),
                        attestations,
                        change_ids: change_ids.clone(),
                    },
                )
                .await,
        )?;
    }

    let mut listed = Vec::new();
    let mut page_token = String::new();
    loop {
        let page = ok(
            "ListAttestations of rows over 4 MiB",
            suite
                .list_attestations(
                    &suite.tokens.read,
                    v1::ListAttestationsRequest {
                        repository: repo.id.clone(),
                        page_size: 1_000,
                        page_token,
                        ..Default::default()
                    },
                )
                .await,
        )?;
        ensure(
            !page.attestations.is_empty(),
            "a page of the large listing is empty",
        )?;
        let bytes: usize = page
            .attestations
            .iter()
            .map(prost::Message::encoded_len)
            .sum();
        ensure(
            bytes <= limits::MAX_BATCH_BYTES,
            format!("a page holds {bytes} bytes of attestations"),
        )?;
        listed.extend(page.attestations.into_iter().map(|stored| stored.id));
        page_token = page.next_page_token;
        if page_token.is_empty() {
            break;
        }
        ensure(listed.len() < written.len(), "the listing does not end")?;
    }
    ensure(
        listed == written,
        format!("the pages list {} of {} rows", listed.len(), written.len()),
    )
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
                    attestation_change_ids: Vec::new(),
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

/// `change_ids_per_attestation`: one call carries attestations of different changes, each
/// linked to the ids of its own entry. A list of another length than the attestations,
/// a call that also sets `change_ids` and a 65th id are refused with nothing stored.
pub(crate) async fn change_ids_per_attestation(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("per-change", "").await?;
    let write = &suite.tokens.write;
    let signer = fixtures::key(43);
    let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let ids = fixtures::change_ids(limits::MAX_CHANGE_IDS + 1);
    let [shared, one, two] = [&ids[0], &ids[1], &ids[2]].map(Clone::clone);
    let list = |change_ids: &[&String]| v1::ChangeIdList {
        change_ids: change_ids.iter().map(|&id| id.clone()).collect(),
    };
    let rows: Vec<(String, v1::Attestation)> = ["of one", "of two", "of neither"]
        .into_iter()
        .map(|name| fixtures::evidence_attestation(&signer, tree, name))
        .collect();
    let stored = ok(
        "PutAttestations with a list of change ids for each attestation",
        suite
            .put_attestations(
                write,
                v1::PutAttestationsRequest {
                    repository: repo.id.clone(),
                    attestations: rows.iter().map(|(_, att)| att.clone()).collect(),
                    change_ids: Vec::new(),
                    // An id twice in an entry is linked once.
                    attestation_change_ids: vec![
                        list(&[&one, &shared]),
                        list(&[&two, &shared, &two]),
                        list(&[]),
                    ],
                },
            )
            .await,
    )?;
    let expected = [
        vec![shared.clone(), one.clone()],
        vec![shared.clone(), two.clone()],
        Vec::new(),
    ];
    ensure(
        stored.stored.len() == rows.len(),
        format!("acknowledged {} of {}", stored.stored.len(), rows.len()),
    )?;
    for (((id, _), expected), stored) in rows.iter().zip(expected).zip(&stored.stored) {
        let mut linked = stored.change_ids.clone();
        linked.sort_unstable();
        let mut expected = expected;
        expected.sort_unstable();
        ensure(
            &stored.id == id && linked == expected,
            format!("acknowledged {linked:?} for {id}, expected {expected:?}"),
        )?;
    }
    let listed = ok(
        "ListAttestations by one attestation's change id",
        suite
            .list_attestations(
                &suite.tokens.read,
                v1::ListAttestationsRequest {
                    repository: repo.id.clone(),
                    change_ids: vec![two.clone()],
                    ..Default::default()
                },
            )
            .await,
    )?;
    ensure(
        listed.attestations.len() == 1 && listed.attestations[0].id == rows[1].0,
        format!("listing by one change answered {:?}", listed.attestations),
    )?;

    let (unstored, att) = fixtures::evidence_attestation(&signer, tree, "refused");
    let both = vec![att.clone(), rows[0].1.clone()];
    let put = |attestations: Vec<v1::Attestation>,
               change_ids: Vec<String>,
               attestation_change_ids: Vec<v1::ChangeIdList>| {
        suite.put_attestations(
            write,
            v1::PutAttestationsRequest {
                repository: repo.id.clone(),
                attestations,
                change_ids,
                attestation_change_ids,
            },
        )
    };
    let bad = [
        (
            "a list shorter than the attestations",
            Vec::new(),
            vec![list(&[&one])],
            None,
        ),
        (
            "a list longer than the attestations",
            Vec::new(),
            vec![list(&[&one]), list(&[&two]), list(&[&two])],
            None,
        ),
        (
            "a change id of one attestation that is not one",
            Vec::new(),
            vec![list(&[&one]), list(&[&"AB".repeat(16)])],
            Some("1"),
        ),
        (
            "both change_ids and attestation_change_ids",
            vec![shared.clone()],
            vec![list(&[&one]), list(&[])],
            None,
        ),
    ];
    for (what, change_ids, lists, index) in bad {
        let what = format!("PutAttestations with {what}");
        let detail = expect_error(
            &what,
            put(both.clone(), change_ids, lists).await,
            tonic::Code::InvalidArgument,
            reef_api::v1::ErrorKind::InvalidArgument,
            "",
        )?;
        ensure(
            detail.metadata.get("index").map(String::as_str) == index,
            format!("{what}: metadata is {:?}", detail.metadata),
        )?;
    }
    // Named twice in one call, an attestation gets both lists, and the 64 are
    // counted over them: the entry that brings a 65th is the one refused.
    let list_of = |ids: &[String]| v1::ChangeIdList {
        change_ids: ids.to_vec(),
    };
    let detail = expect_error(
        "PutAttestations with 65 change ids over two entries of one attestation",
        put(
            vec![att.clone(), att.clone()],
            Vec::new(),
            vec![list_of(&ids[..40]), list_of(&ids[40..])],
        )
        .await,
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reef_api::error::ATTESTATION_INVALID,
    )?;
    ensure(
        detail.metadata.get("why").map(String::as_str) == Some("change_ids")
            && detail.metadata.get("index").map(String::as_str) == Some("1"),
        format!("65 ids over two entries: metadata is {:?}", detail.metadata),
    )?;
    ensure(
        by_id(suite, &repo.id, &unstored).await?.is_empty(),
        "a refused call stored an attestation",
    )
}
