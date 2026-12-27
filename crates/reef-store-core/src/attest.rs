//! Attestation validation, witness merge and chains (ADR 0127 decision 11;
//! ADR 0129 decision 8).

use std::collections::BTreeSet;

use reef_api::store::v1;
use reef_evidence::sigstore::TrustedRoot;
use tonic::Status;

/// One verified witness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckedWitness {
    /// The key id computed from `public_key`.
    pub key_id: String,
    /// The witness envelope.
    pub envelope: Vec<u8>,
    /// The witness signer's SubjectPublicKeyInfo.
    pub public_key: Vec<u8>,
}

/// One verified attestation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checked {
    /// The attestation's SHA-256 id.
    pub id: String,
    /// Its canonical envelope bytes.
    pub canonical: Vec<u8>,
    /// Its signer's SubjectPublicKeyInfo.
    pub public_key: Vec<u8>,
    /// Its certificate envelope, empty when uncertified.
    pub certificate: Vec<u8>,
    /// The certificate signer's SubjectPublicKeyInfo.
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

/// Validates a `PutAttestations` request: bounds, then every attestation.
pub fn validate_put(
    _request: &v1::PutAttestationsRequest,
    _root: &TrustedRoot,
) -> Result<Vec<Checked>, Status> {
    todo!()
}

/// What the store already holds for one attestation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Existing {
    /// Its stored witnesses' key ids, in stored order.
    pub key_ids: Vec<String>,
    /// Its stored change ids (a set, iterated in order).
    pub change_ids: BTreeSet<String>,
}

/// What merging one attestation does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merge {
    /// Witnesses to add, in arrival order (existing ones are not repeated).
    pub witnesses: Vec<CheckedWitness>,
    /// The attestation's change ids after the merge.
    pub change_ids: Vec<String>,
    /// Whether the attestation takes a new sequence.
    pub new_sequence: bool,
}

/// Merges `checked` into an existing attestation, or creates one.
pub fn merge(
    _index: usize,
    _existing: Option<&Existing>,
    _checked: &Checked,
    _change_ids: &[String],
) -> Result<Merge, Status> {
    todo!()
}

/// The next attestation chain: `blake3(previous ‖ attestation id ‖ witness
/// key ids)`, length-prefixed.
pub fn att_chain(
    _previous: &[u8; 32],
    _attestation_id: &str,
    _witness_key_ids: &[String],
) -> [u8; 32] {
    todo!()
}

/// The witnesses one response carries: `preferred` key ids first, then the
/// earliest stored, at most four.
pub fn response_witnesses(
    _stored: &[CheckedWitness],
    _preferred: &[String],
) -> Vec<v1::Witness> {
    todo!()
}

/// A validated `ListAttestations` request's page limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListFilter {
    /// The page size, 0 as 100 and at most 1,000.
    pub limit: usize,
}

/// Validates a `ListAttestations` request's page size.
pub fn validate_list(_request: &v1::ListAttestationsRequest) -> Result<ListFilter, Status> {
    todo!()
}

#[cfg(test)]
mod tests {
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
    fn att_chain_covers_witness_sets() {
        let prev = [0u8; 32];
        let keys = vec!["aa".repeat(32), "bb".repeat(32)];
        let reversed = vec!["bb".repeat(32), "aa".repeat(32)];
        let fewer = vec!["aa".repeat(32)];
        let base = att_chain(&prev, "id", &keys);
        assert_eq!(base, att_chain(&prev, "id", &keys));
        assert_ne!(base, att_chain(&prev, "id", &reversed));
        assert_ne!(base, att_chain(&prev, "id", &fewer));
        assert_ne!(base, att_chain(&prev, "id", &[]));
        assert_ne!(base, att_chain(&prev, "other", &keys));
        assert_ne!(base, att_chain(&[1u8; 32], "id", &keys));
        assert_eq!(base.len(), 32);
    }

    #[test]
    fn a_seventeenth_key_is_refused() {
        // A new attestation with 17 distinct witnesses.
        let seventeen: Vec<CheckedWitness> = (0..=MAX_WITNESSES as u8).map(witness).collect();
        let status = merge(0, None, &checked("a", seventeen), &[]).expect_err("17 witnesses");
        let detail = reef_api::error::detail(&status).expect("ErrorDetail");
        assert_eq!(detail.reason, reef_api::error::ATTESTATION_INVALID);
        assert_eq!(detail.metadata.get("why").map(String::as_str), Some("witnesses"));
        assert_eq!(detail.metadata.get("index").map(String::as_str), Some("0"));

        // An existing attestation at 16 keys refusing a 17th key.
        let existing = Existing {
            key_ids: (0..MAX_WITNESSES as u8).map(|key| format!("{key:064x}")).collect(),
            change_ids: BTreeSet::new(),
        };
        let added = checked("a", vec![witness(40)]);
        let status = merge(3, Some(&existing), &added, &[]).expect_err("17th key");
        let detail = reef_api::error::detail(&status).expect("ErrorDetail");
        assert_eq!(detail.reason, reef_api::error::ATTESTATION_INVALID);
        assert_eq!(detail.metadata.get("why").map(String::as_str), Some("witnesses"));
        assert_eq!(detail.metadata.get("index").map(String::as_str), Some("3"));
        assert_eq!(detail.metadata.get("witness").map(String::as_str), Some("0"));
    }

    #[test]
    fn a_known_witness_is_not_gained_twice() {
        let existing = Existing {
            key_ids: vec![witness(1).key_id],
            change_ids: BTreeSet::from(["c1".to_owned()]),
        };
        let incoming = checked("a", vec![witness(1), witness(2)]);
        let merged = merge(0, Some(&existing), &incoming, &["c2".to_owned(), "c1".to_owned()])
            .expect("merges");
        assert_eq!(merged.witnesses, vec![witness(2)]);
        assert!(merged.new_sequence);
        assert_eq!(merged.change_ids, vec!["c1".to_owned(), "c2".to_owned()]);

        // Sending the same set again gains nothing and keeps the sequence.
        let existing = Existing {
            key_ids: vec![witness(1).key_id, witness(2).key_id],
            change_ids: BTreeSet::from(["c1".to_owned(), "c2".to_owned()]),
        };
        let merged = merge(0, Some(&existing), &incoming, &["c2".to_owned()])
            .expect("merges");
        assert!(merged.witnesses.is_empty());
        assert!(!merged.new_sequence);
        assert_eq!(merged.change_ids, vec!["c1".to_owned(), "c2".to_owned()]);

        // A new attestation keeps every witness and takes a new sequence.
        let fresh = merge(0, None, &incoming, &["c1".to_owned(), "c1".to_owned()]).expect("new");
        assert_eq!(fresh.witnesses, vec![witness(1), witness(2)]);
        assert!(fresh.new_sequence);
        assert_eq!(fresh.change_ids, vec!["c1".to_owned()]);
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
