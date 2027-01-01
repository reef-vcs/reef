//! Uploads, listings and attestations stay within the store's limits.

use std::time::{Duration, UNIX_EPOCH};

use reef_api::store::v1;
use reef_evidence::{Claim, CommitDigest, Outcome, SigningKey, TreeDigest, provenance};
use reef_objects::Object;
use reef_store_testing::MemoryStore;
use reef_store_testing::conformance::Control as _;
use reef_sync::{AttestationQuery, NewAttestation, ObjectState, SyncError};

use crate::support::{
    apply, bookmark, commit_on, encode, fixture, fixture_with, large_commit, upload,
};

#[tokio::test(start_paused = true)]
async fn an_advertised_batch_size_is_obeyed() {
    let fixture = fixture_with(MemoryStore::builder().max_batch_entries(25)).await;
    assert_eq!(fixture.store.info().limits.max_batch_entries, 25);
    let blobs: Vec<Vec<u8>> = (0..100u8).map(|n| encode(&Object::Blob(&[n])).1).collect();
    let states = fixture
        .repository
        .put_objects(&blobs)
        .await
        .expect("uploaded in batches of 25");
    assert_eq!(states, vec![ObjectState::Complete; 100]);
}

#[tokio::test(start_paused = true)]
async fn batches_stay_under_the_byte_limit() {
    let fixture = fixture().await;
    // 4 MiB of blobs: more than one call carries.
    let blobs: Vec<Vec<u8>> = (0..16u8)
        .map(|n| encode(&Object::Blob(&vec![n; 256 << 10])).1)
        .collect();
    let states = fixture
        .repository
        .put_objects(&blobs)
        .await
        .expect("uploaded in several calls");
    assert_eq!(states, vec![ObjectState::Complete; 16]);
}

#[tokio::test(start_paused = true)]
async fn a_large_object_goes_in_parts_in_its_place_and_survives_a_lost_answer() {
    let fixture = fixture().await;
    let (large_id, large) = large_commit();
    let (child_id, child) = commit_on(1, large_id, "on the large one");
    // The probe, the first part, then the second, whose answer is lost.
    fixture.memory.lose_answer(3);
    let states = fixture
        .repository
        .put_objects(&[large, child])
        .await
        .expect("uploaded");
    // The child is complete only because its parent was stored before it.
    assert_eq!(states, vec![ObjectState::Complete; 2]);
    assert_eq!(
        fixture
            .repository
            .check_objects(&[large_id, child_id, crate::support::commit(9).0])
            .await
            .expect("checked"),
        vec![
            ObjectState::Complete,
            ObjectState::Complete,
            ObjectState::Missing
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn an_object_over_the_limit_is_not_sent() {
    let fixture = fixture().await;
    let error = fixture
        .repository
        .put_objects(&[vec![0; (16 << 20) + 1]])
        .await
        .expect_err("too large");
    assert!(matches!(error, SyncError::Invalid(_)), "{error:?}");
}

#[tokio::test(start_paused = true)]
async fn every_page_of_refs_and_operations_is_read() {
    let fixture = fixture().await;
    let [a] = upload(&fixture.repository, [1]).await;
    for batch in 0..2 {
        let updates: Vec<_> = (0..750)
            .map(|n| bookmark(&format!("b{batch}-{n}"), None, Some(a)))
            .collect();
        apply(&fixture.repository, &updates).await;
    }
    let listed = fixture.repository.list_refs(&[], &[]).await.expect("refs");
    assert_eq!(listed.refs.len(), 1500);
    assert_eq!(listed.position.sequence, 3);
    assert!(
        fixture
            .memory
            .seed_operations(fixture.repository.id(), 2500)
    );
    let operations = fixture
        .repository
        .list_store_operations(1)
        .await
        .expect("operations");
    assert_eq!(operations.len(), 2502);
}

fn evidence(signer: &SigningKey, tree: u32) -> v1::Attestation {
    let claim = Claim {
        kind: "test".to_owned(),
        result: Outcome::Pass,
        target: Some("//:all".to_owned()),
        started_on: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        finished_on: UNIX_EPOCH + Duration::from_secs(1_700_000_060),
        artifacts: Vec::new(),
        annotations: std::collections::BTreeMap::new().into_iter().collect(),
    };
    let tree = TreeDigest::git(&format!("{tree:040x}")).expect("a tree id");
    v1::Attestation {
        envelope: claim.sign(&tree, signer).expect("signed").to_bytes(),
        public_key: signer.public_key().spki().to_vec(),
        ..v1::Attestation::default()
    }
}

fn row(signer: &SigningKey, tree: u32, change: &str) -> NewAttestation {
    NewAttestation {
        attestation: evidence(signer, tree),
        change_ids: vec![change.to_owned()],
    }
}

#[tokio::test(start_paused = true)]
async fn attestations_of_different_changes_share_calls() {
    let fixture = fixture().await;
    let signer = SigningKey::from_seed(&[3; 32]).expect("a key");
    let (first, second) = ("a".repeat(32), "b".repeat(32));
    // More than one call holds, with another change's rows among them: two calls, not one for
    // each change.
    let rows: Vec<_> = (0..63)
        .map(|n| row(&signer, n, if n % 20 == 0 { &second } else { &first }))
        .collect();
    let ids = fixture
        .repository
        .put_attestations(&rows)
        .await
        .expect("stored");
    let calls = fixture.memory.calls();
    let puts = calls
        .iter()
        .filter(|call| *call == "PutAttestations")
        .count();
    assert_eq!(puts, 2, "{calls:?}");
    for (change, rows) in [(&first, 59), (&second, 4)] {
        let listed = fixture
            .repository
            .list_attestations(AttestationQuery {
                change_ids: vec![change.clone()],
                ..AttestationQuery::default()
            })
            .await
            .expect("listed");
        assert_eq!(listed.len(), rows, "{change}");
        assert!(listed.iter().all(|a| a.change_ids == [change.clone()]));
    }
    let one = fixture
        .repository
        .list_attestations(AttestationQuery {
            ids: vec![ids[20].clone()],
            ..AttestationQuery::default()
        })
        .await
        .expect("listed");
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].attestation.envelope, rows[20].attestation.envelope);
}

#[tokio::test(start_paused = true)]
async fn a_change_id_no_store_accepts_is_not_sent() {
    let fixture = fixture().await;
    let signer = SigningKey::from_seed(&[3; 32]).expect("a key");
    let change = "a".repeat(32);
    for bad in [String::new(), "AB".repeat(16), "f".repeat(31)] {
        // The good row's group sorts before the last bad one, so only a
        // check made before any request keeps it from being stored.
        let rows = [row(&signer, 0, &change), row(&signer, 1, &bad)];
        let error = fixture
            .repository
            .put_attestations(&rows)
            .await
            .expect_err("refused");
        assert!(
            matches!(&error, SyncError::Invalid(why) if why.contains("attestation 1")),
            "{bad:?}: {error:?}"
        );
    }
    let listed = fixture
        .repository
        .list_attestations(AttestationQuery::default())
        .await
        .expect("listed");
    assert_eq!(listed, []);
}

fn provenance_row(signer: &SigningKey, change: &str) -> NewAttestation {
    let record = provenance::Record {
        commit: CommitDigest::git(&"c".repeat(40)).expect("a commit id"),
        change_id: change.to_owned(),
        tree: None,
        workspace: "0123456789abcdef".to_owned(),
        kind: "watcher".to_owned(),
        session: "ses_41c9e07ab2d35f18".to_owned(),
        sequence: 1,
        agent: None,
        recorded_on_ms: 1_700_000_000_000,
        context: provenance::Context::default(),
    };
    NewAttestation {
        attestation: v1::Attestation {
            envelope: provenance::sign(signer, &record)
                .expect("a record")
                .to_bytes(),
            public_key: signer.public_key().spki().to_vec(),
            ..v1::Attestation::default()
        },
        change_ids: vec![change.to_owned()],
    }
}

#[tokio::test(start_paused = true)]
async fn an_envelope_not_in_canonical_form_is_not_sent() {
    let fixture = fixture().await;
    let signer = SigningKey::from_seed(&[3; 32]).expect("a key");
    // The good rows' group sorts first, so only a check made before any
    // request keeps them from being stored.
    let (early, late) = ("0".repeat(32), "f".repeat(32));
    // Valid envelopes, which a store keeps in another form under another id.
    let spellings: [fn(&mut Vec<u8>); 2] = [
        |envelope| envelope.insert(0, b' '),
        |envelope| envelope.retain(|&byte| byte != b'='),
    ];
    for respell in spellings {
        for bad in [row(&signer, 2, &late), provenance_row(&signer, &late)] {
            for at in 0..3 {
                let mut bad = bad.clone();
                let canonical = bad.attestation.envelope.clone();
                respell(&mut bad.attestation.envelope);
                assert_ne!(bad.attestation.envelope, canonical);
                let mut rows = vec![row(&signer, 0, &early), row(&signer, 1, &early)];
                rows.insert(at, bad);
                let error = fixture
                    .repository
                    .put_attestations(&rows)
                    .await
                    .expect_err("refused");
                assert!(
                    matches!(&error, SyncError::Invalid(why) if why.contains(&format!("attestation {at}"))),
                    "{error:?}"
                );
            }
        }
    }
    let listed = fixture
        .repository
        .list_attestations(AttestationQuery::default())
        .await
        .expect("listed");
    assert_eq!(listed, []);

    // In canonical form, the same rows are stored.
    let rows = [row(&signer, 0, &early), provenance_row(&signer, &late)];
    fixture
        .repository
        .put_attestations(&rows)
        .await
        .expect("stored");
}

#[tokio::test(start_paused = true)]
async fn a_row_with_more_than_64_change_ids_is_not_sent() {
    let fixture = fixture().await;
    let signer = SigningKey::from_seed(&[3; 32]).expect("a key");
    let ids: Vec<String> = (0..65).map(|n| format!("1{n:031x}")).collect();
    let mut within = row(&signer, 1, &ids[0]);
    within.change_ids = ids[..64].to_vec();
    within.change_ids.push(ids[0].clone());
    fixture
        .repository
        .put_attestations(std::slice::from_ref(&within))
        .await
        .expect("64 distinct ids");

    // The good row's group sorts first, so only a check made before any
    // request keeps it from being stored.
    let mut over = row(&signer, 2, &ids[0]);
    over.change_ids = ids.clone();
    let rows = [row(&signer, 3, &"0".repeat(32)), over];
    let error = fixture
        .repository
        .put_attestations(&rows)
        .await
        .expect_err("refused");
    assert!(
        matches!(&error, SyncError::Invalid(why) if why.contains("attestation 1")),
        "{error:?}"
    );
    let listed = fixture
        .repository
        .list_attestations(AttestationQuery::default())
        .await
        .expect("listed");
    assert_eq!(listed.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_refused_attestation_is_named_by_the_callers_row() {
    let fixture = fixture().await;
    let signer = SigningKey::from_seed(&[3; 32]).expect("a key");
    let (first, second) = ("a".repeat(32), "b".repeat(32));
    let mut bad = row(&signer, 1, &second);
    bad.attestation.public_key = SigningKey::from_seed(&[4; 32])
        .expect("a key")
        .public_key()
        .spki()
        .to_vec();
    let rows = [row(&signer, 0, &first), bad, row(&signer, 2, &first)];
    let error = fixture
        .repository
        .put_attestations(&rows)
        .await
        .expect_err("refused");
    assert!(
        matches!(&error, SyncError::AttestationRefused { row: 1, code, why, witness: None } if code == "key_id" && !why.is_empty()),
        "{error:?}"
    );
}
