//! Builders the conformance cases share: Reef objects, evidence envelopes
//! and witnesses, all made through `reef-objects` and `reef-evidence`.

use std::time::{Duration, UNIX_EPOCH};

use reef_api::store::v1;
use reef_evidence::provenance::{self, CommitDigest};
use reef_evidence::session::{
    Actor, Binding, Custody, IdentityKind, IdentityRef, Issuer, IssuerKind, PresenceProof, certify,
};
use reef_evidence::witness::{Timestamp, WitnessKind, WitnessStatement, sign_witness};
use reef_evidence::{
    Claim, Envelope, Outcome, PAYLOAD_TYPE, SigningKey, TreeDigest, Verified, pae,
};
use reef_objects::{ChunkList, Commit, Entry, EntryValue, Object, ObjectId, Person, Tree};

use crate::conformance::limits;

/// A deterministic signing key from `seed`.
pub(crate) fn key(seed: u8) -> SigningKey {
    SigningKey::from_seed(&[seed; 32]).expect("a seed is a valid ed25519 key")
}

/// A blob entry's encoding and id.
pub(crate) fn blob(content: &[u8]) -> (ObjectId, Vec<u8>) {
    encode(&Object::Blob(content))
}

/// A symlink entry's encoding and id.
pub(crate) fn symlink(target: &[u8]) -> (ObjectId, Vec<u8>) {
    encode(&Object::Symlink(target))
}

/// A tree's encoding and id.
pub(crate) fn tree(entries: Vec<Entry<'_>>) -> (ObjectId, Vec<u8>) {
    encode(&Object::Tree(Tree { entries }))
}

/// A chunk list's encoding and id.
pub(crate) fn chunk_list(
    level: u8,
    total_size: u64,
    children: Vec<(ObjectId, u64)>,
) -> (ObjectId, Vec<u8>) {
    encode(&Object::ChunkList(ChunkList {
        level,
        total_size,
        children,
    }))
}

/// Any object's encoding and id.
pub(crate) fn encode(object: &Object<'_>) -> (ObjectId, Vec<u8>) {
    let mut bytes = Vec::new();
    object.encode(&mut bytes);
    (ObjectId::of(&bytes), bytes)
}

/// A file tree entry.
pub(crate) fn file_entry(name: &str, id: ObjectId, executable: bool, size: u64) -> Entry<'_> {
    Entry {
        name,
        value: EntryValue::File {
            id,
            executable,
            size,
        },
        git_mode: None,
    }
}

/// A subdirectory entry.
pub(crate) fn tree_entry(name: &str, id: ObjectId) -> Entry<'_> {
    Entry {
        name,
        value: EntryValue::Tree(id),
        git_mode: None,
    }
}

/// A commit's encoding and id. `parents` may hold [`ObjectId::ROOT_COMMIT`].
pub(crate) fn commit(
    parents: Vec<ObjectId>,
    tree_id: ObjectId,
    change_id: [u8; 16],
) -> (ObjectId, Vec<u8>) {
    commit_with_trees(parents, vec![tree_id], change_id)
}

/// A commit over several tree terms, an odd count.
pub(crate) fn commit_with_trees(
    parents: Vec<ObjectId>,
    trees: Vec<ObjectId>,
    change_id: [u8; 16],
) -> (ObjectId, Vec<u8>) {
    let person = Person {
        name: "Reef Conformance",
        email: "conformance@example.test",
        millis: 1_700_000_000_000,
        tz_minutes: 0,
    };
    let object = Object::Commit(Commit {
        parents,
        predecessors: Vec::new(),
        trees,
        labels: Vec::new(),
        change_id,
        description: "a conformance commit",
        author: person.clone(),
        committer: person,
        git_origin: &[],
        signature: &[],
    });
    encode(&object)
}

/// A commit over the empty tree with the root commit as its parent: complete
/// on its own, with change id `seed` repeated.
pub(crate) fn empty_commit(seed: u8) -> (ObjectId, Vec<u8>) {
    commit(
        vec![ObjectId::ROOT_COMMIT],
        ObjectId::EMPTY_TREE,
        [seed; 16],
    )
}

/// A valid evidence attestation about `tree_hex`, by `signer`.
#[allow(
    clippy::default_trait_access,
    reason = "the annotation map is serde_json's, which this crate does not depend on"
)]
pub(crate) fn evidence_attestation(
    signer: &SigningKey,
    tree_hex: &str,
    target: &str,
) -> (String, v1::Attestation) {
    let claim = Claim {
        kind: "test".to_owned(),
        result: Outcome::Pass,
        target: Some(target.to_owned()),
        started_on: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        finished_on: UNIX_EPOCH + Duration::from_secs(1_700_000_060),
        artifacts: Vec::new(),
        annotations: Default::default(),
    };
    let tree = TreeDigest::git(tree_hex).expect("a tree hex id");
    let envelope = claim.sign(&tree, signer).expect("a valid claim");
    let bytes = envelope.to_bytes();
    let id = Verified::check(&bytes, signer.public_key().spki())
        .expect("the claim it just signed verifies")
        .id;
    (
        id,
        v1::Attestation {
            envelope: bytes,
            public_key: signer.public_key().spki().to_vec(),
            certificate: Vec::new(),
            issuer_public_key: Vec::new(),
            witnesses: Vec::new(),
        },
    )
}

/// `count` change ids, in order.
pub(crate) fn change_ids(count: usize) -> Vec<String> {
    (0..count).map(|n| format!("{n:032x}")).collect()
}

/// A session certificate binding `signer`'s key, issued by `authority`.
pub(crate) fn certificate(signer: &SigningKey, authority: &SigningKey) -> Vec<u8> {
    session_certificate(signer, authority, 1_700_000_000_000).to_bytes()
}

/// [`certificate`] issued again later, for a later window.
pub(crate) fn reissued_certificate(signer: &SigningKey, authority: &SigningKey) -> Vec<u8> {
    session_certificate(signer, authority, 1_700_000_100_000).to_bytes()
}

/// A [`certificate`] sent in at most 65,536 bytes, its base64 unpadded, whose
/// canonical form is longer.
pub(crate) fn stretched_certificate(signer: &SigningKey, authority: &SigningKey) -> Vec<u8> {
    let payload = session_certificate(signer, authority, 1_700_000_000_000)
        .payload_bytes()
        .expect("base64 payload");
    let payload = String::from_utf8(payload).expect("a JSON payload");
    stretched(|padding| {
        let padded = payload.replacen(
            r#""predicate":{"#,
            &format!(r#""predicate":{{"pad":"{}","#, "x".repeat(padding)),
            1,
        );
        let signature = authority.sign_bytes(&pae(PAYLOAD_TYPE, padded.as_bytes()));
        Envelope::new(
            PAYLOAD_TYPE,
            padded.as_bytes(),
            authority.public_key().id().as_str(),
            &signature,
        )
        .to_bytes()
    })
}

fn session_certificate(
    signer: &SigningKey,
    authority: &SigningKey,
    not_before_ms: i64,
) -> Envelope {
    let binding = Binding {
        public_key: signer.public_key().clone(),
        identity: IdentityRef {
            id: "idn_8f3a0c2d91e4b675".to_owned(),
            name: "alice".to_owned(),
            kind: IdentityKind::Person,
        },
        actor: Actor::Agent,
        agent: None,
        session: "ses_41c9e07ab2d35f18".to_owned(),
        presence: PresenceProof::None,
        custody: Custody::Client,
        not_before_ms,
        not_after_ms: not_before_ms + 600_000,
        issuer: Issuer {
            kind: IssuerKind::ReefDaemon,
            key_id: authority.public_key().id().clone(),
            host: "conformance".to_owned(),
        },
    };
    certify(authority, &binding).expect("a valid binding")
}

/// The first of `canonical(padding)` over 65,536 bytes, its base64 padding
/// removed, which brings it back within them.
fn stretched(canonical: impl Fn(usize) -> Vec<u8>) -> Vec<u8> {
    let mut padding = (limits::MAX_ENVELOPE_BYTES - canonical(0).len()) * 3 / 4 - 8;
    let mut envelope = canonical(padding);
    while envelope.len() <= limits::MAX_ENVELOPE_BYTES {
        padding += 1;
        envelope = canonical(padding);
    }
    envelope.retain(|byte| *byte != b'=');
    assert!(
        envelope.len() <= limits::MAX_ENVELOPE_BYTES,
        "unpadded, it is within the limit"
    );
    envelope
}

/// An evidence attestation sent in at most 65,536 bytes, its base64
/// unpadded, whose canonical form is longer.
pub(crate) fn stretched_attestation(signer: &SigningKey) -> v1::Attestation {
    let tree = TreeDigest::git("4b825dc642cb6eb9a060e54bf8d69288fbee4904").expect("a tree hex id");
    let canonical = |padding: usize| {
        let claim = Claim {
            kind: "test".to_owned(),
            result: Outcome::Pass,
            target: None,
            started_on: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            finished_on: UNIX_EPOCH + Duration::from_secs(1_700_000_060),
            artifacts: Vec::new(),
            annotations: [("pad".to_owned(), "x".repeat(padding).into())]
                .into_iter()
                .collect(),
        };
        claim.sign(&tree, signer).expect("a valid claim").to_bytes()
    };
    v1::Attestation {
        envelope: stretched(canonical),
        public_key: signer.public_key().spki().to_vec(),
        ..v1::Attestation::default()
    }
}

/// A valid provenance attestation about `commit`, by `signer`.
pub(crate) fn provenance_attestation(signer: &SigningKey, commit: CommitDigest) -> v1::Attestation {
    let record = provenance::Record {
        commit,
        change_id: "8f3a0c2d91e4b6751c2d0e9f4a7b3c18".to_owned(),
        tree: None,
        workspace: "0123456789abcdef".to_owned(),
        kind: "watcher".to_owned(),
        session: "ses_41c9e07ab2d35f18".to_owned(),
        sequence: 1,
        agent: None,
        recorded_on_ms: 1_700_000_000_000,
        context: provenance::Context::default(),
    };
    v1::Attestation {
        envelope: provenance::sign(signer, &record)
            .expect("a valid record")
            .to_bytes(),
        public_key: signer.public_key().spki().to_vec(),
        ..v1::Attestation::default()
    }
}

/// A valid witness over `attestation_id` by `signer` at `millis`.
pub(crate) fn witness(attestation_id: &str, millis: i64, signer: &SigningKey) -> v1::Witness {
    let statement = WitnessStatement {
        attestation: attestation_id.to_owned(),
        witnessed_on: Timestamp::from_millis(millis),
        kind: WitnessKind::ReefDaemon,
    };
    let envelope = sign_witness(&statement, signer).expect("a valid witness statement");
    v1::Witness {
        envelope: envelope.to_bytes(),
        public_key: signer.public_key().spki().to_vec(),
    }
}

/// A witness envelope claiming `other`'s key id in its predicate while
/// signed by `signer`.
pub(crate) fn witness_claiming(
    attestation_id: &str,
    millis: i64,
    signer: &SigningKey,
    other: &SigningKey,
) -> v1::Witness {
    let statement = WitnessStatement {
        attestation: attestation_id.to_owned(),
        witnessed_on: Timestamp::from_millis(millis),
        kind: WitnessKind::ReefDaemon,
    };
    let envelope = sign_witness(&statement, signer).expect("a valid witness statement");
    let mut payload = envelope.payload_bytes().expect("base64 payload");
    let own = signer.public_key().id().as_str().as_bytes().to_vec();
    let claimed = other.public_key().id().as_str().as_bytes().to_vec();
    if let Some(position) = payload
        .windows(own.len())
        .position(|window| window == own.as_slice())
    {
        payload[position..position + own.len()].copy_from_slice(&claimed);
    }
    let signature = signer.sign_bytes(&pae(PAYLOAD_TYPE, &payload));
    let forged = Envelope::new(
        PAYLOAD_TYPE,
        &payload,
        signer.public_key().id().as_str(),
        &signature,
    );
    v1::Witness {
        envelope: forged.to_bytes(),
        public_key: signer.public_key().spki().to_vec(),
    }
}

/// The same evidence with one base64 digit of its signature changed.
pub(crate) fn broken_signature(attestation: &v1::Attestation) -> v1::Attestation {
    let mut broken = attestation.clone();
    let text = String::from_utf8(broken.envelope.clone()).expect("UTF-8 envelope");
    let marker = "\"sig\":\"";
    let start = text.find(marker).expect("a signature field") + marker.len();
    let original = text.as_bytes()[start];
    let replacement = if original == b'A' { b'B' } else { b'A' };
    let mut edited = text.into_bytes();
    edited[start] = replacement;
    broken.envelope = edited;
    broken
}
