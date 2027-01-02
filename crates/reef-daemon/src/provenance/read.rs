//! Reading provenance records (R3.04): every read checks each record in
//! ADR 0055's order, and takes every field it reports from the verified
//! payload, never from the columns, as evidence reads do.
//!
//! 1. The envelope, its key from `evidence_keys`, the signature, the
//!    statement; then every index column must equal the payload, the id
//!    must be the canonical envelope's SHA-256. All of that is
//!    `SIGNATURE_CHECK_VALID`; anything else `INVALID`. The signature check
//!    itself depends only on the envelope's bytes and the public key's, so
//!    its verified result is cached in memory keyed by the BLAKE3 digest of
//!    both (#591); the column comparisons still run on every read.
//! 2. The key's identity: R3.03's certificate check and status at the
//!    record's `recorded_at`, the daemon being its own witness. On top of
//!    R3.03's rules, a certificate whose custody is not `daemon`, or whose
//!    session is not the record's, makes the identity `INVALID`: a
//!    client's key cannot sign provenance that reads as the daemon's, and a
//!    held key cannot vouch for another session. The keys and their
//!    revocations are read again on every read, never cached.
//!
//! The keys of a page are looked up in one query, and each distinct
//! certificate is checked once.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use reef_api::v1;
use reef_evidence::TreeDigest;
use reef_evidence::provenance::{Checked, Record, check, context_digest};
use reef_evidence::session::Custody;

use super::session::context_message;
use crate::db::{Db, DbError, DeclaredColumns, StoredProvenance};
use crate::identity::read::{ReadKey, key_identity, read_keys, unverified_identity};
use crate::model::Timestamp;
use crate::service::convert::timestamp;

/// The most verified records kept in memory. Entries are evicted oldest
/// first past this many distinct envelope-key pairs.
const CACHE_CAPACITY: usize = 20_000;

/// A signature check's inputs: the BLAKE3 digest of the envelope's bytes and
/// of the public key's bytes. Different bytes share an entry only on a
/// BLAKE3 collision.
type VerdictKey = ([u8; 32], [u8; 32]);

/// What a read uses from a verified record: its parsed record, id, key id
/// and whether the envelope was canonical when checked. The canonical
/// envelope and decoded payload are dropped: the cache key already covers
/// the envelope bytes, and no read uses the payload after checking.
struct Verified {
    record: Record,
    id: String,
    key_id: String,
    canonical: bool,
}

impl Verified {
    /// What reads keep from `checked`, checked against `envelope`, the
    /// bytes whose cache key it was verified under.
    fn new(envelope: &[u8], checked: Checked) -> Verified {
        let canonical = checked.canonical == envelope;
        let key_id = checked.key_id().to_string();
        let id = checked.id;
        let record = checked.record;
        Verified {
            record,
            id,
            key_id,
            canonical,
        }
    }

    /// The signer's key id.
    fn key_id(&self) -> &str {
        &self.key_id
    }
}

/// Verified records by the bytes they verified over.
#[derive(Default)]
struct VerifiedCache {
    entries: HashMap<VerdictKey, Arc<Verified>>,
    order: VecDeque<VerdictKey>,
}

impl VerifiedCache {
    /// The cached result for `key`.
    fn get(&self, key: &VerdictKey) -> Option<Arc<Verified>> {
        self.entries.get(key).cloned()
    }

    /// Keeps `checked` for `key`, evicting the oldest entry when full. A
    /// concurrent reader may have stored `key` meanwhile; its result is the
    /// same, so keep the first.
    fn insert(&mut self, key: VerdictKey, checked: Arc<Verified>) {
        if self.entries.contains_key(&key) {
            return;
        }
        if self.entries.len() >= CACHE_CAPACITY
            && let Some(oldest) = self.order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        self.order.push_back(key);
        self.entries.insert(key, checked);
    }
}

/// The process's verified records.
static VERIFIED: LazyLock<Mutex<VerifiedCache>> =
    LazyLock::new(|| Mutex::new(VerifiedCache::default()));

fn fingerprint(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

/// `envelope`'s signature checked with `public_key`, verifying it the first
/// time this pair of bytes is seen and returning the cached result after.
/// `None` when the signature does not verify, which is not cached.
fn verified(envelope: &[u8], public_key: &[u8]) -> Option<Arc<Verified>> {
    let key = (fingerprint(envelope), fingerprint(public_key));
    if let Some(checked) = VERIFIED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
    {
        return Some(checked);
    }
    #[cfg(any(test, feature = "testing"))]
    record_signature_check(envelope);
    let checked = Arc::new(Verified::new(envelope, check(envelope, public_key).ok()?));
    VERIFIED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key, Arc::clone(&checked));
    Some(checked)
}

/// Whether `checked` is `stored`'s record: its canonical form, its id, and
/// every index column.
fn matches(stored: &StoredProvenance, checked: &Verified) -> bool {
    let row = &stored.row;
    let record = &checked.record;
    let context = &record.context;
    checked.canonical
        && checked.id == row.id
        && row.format == 1
        && row.commit_id == record.commit.as_str()
        && row.change_id == record.change_id
        && row.tree_id.as_deref() == record.tree.as_ref().map(TreeDigest::as_str)
        && row.workspace_id == record.workspace
        && row.session_id == record.session
        && u64::try_from(row.sequence).ok() == Some(record.sequence)
        && row.kind == record.kind
        && row.key_id == checked.key_id()
        && row.agent == record.agent
        && row.declared
            == DeclaredColumns {
                model: context.model.clone(),
                harness: context.harness.clone(),
                task: context.task.clone(),
                instruction_sha256: context.instruction_sha256.clone(),
                client_session: context.client_session.clone(),
            }
        && row.context_digest == context_digest(context)
        && row.recorded_at.0 == record.recorded_on_ms
}

/// Test hook: how many provenance signatures the process has checked, by
/// the BLAKE3 digest of the envelope's bytes.
#[cfg(any(test, feature = "testing"))]
static SIGNATURE_CHECKS: LazyLock<Mutex<HashMap<[u8; 32], u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// A test-only signature check of `envelope`.
#[cfg(any(test, feature = "testing"))]
fn record_signature_check(envelope: &[u8]) {
    *SIGNATURE_CHECKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(fingerprint(envelope))
        .or_insert(0) += 1;
}

/// Test hook: how many times the process has checked `envelope`'s
/// signature since it started.
#[cfg(any(test, feature = "testing"))]
#[doc(hidden)]
pub fn signature_checks(envelope: &[u8]) -> u64 {
    SIGNATURE_CHECKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&fingerprint(envelope))
        .copied()
        .unwrap_or(0)
}

/// `rows` read as the API's records; with `with_envelope`, each carries its
/// canonical envelope. Blocking: the checks are CPU work.
pub fn read_records(
    db: &Db,
    rows: Vec<StoredProvenance>,
    with_envelope: bool,
) -> Result<Vec<v1::ProvenanceRecord>, DbError> {
    let checked: Vec<(StoredProvenance, Option<Arc<Verified>>)> = rows
        .into_iter()
        .map(|stored| {
            let checked = stored
                .public_key
                .as_deref()
                .and_then(|key| verified(&stored.row.envelope, key));
            (stored, checked)
        })
        .collect();
    let key_ids: BTreeSet<&str> = checked
        .iter()
        .filter_map(|(_, checked)| checked.as_ref().map(|c| c.key_id()))
        .collect();
    let keys: HashMap<String, ReadKey> = if key_ids.is_empty() {
        HashMap::new()
    } else {
        let rows = db.session_keys_by_id(&key_ids.into_iter().collect::<Vec<_>>())?;
        // Provenance is signed by daemon-held keys, never keyless ones.
        read_keys(db, rows, None)?
            .into_iter()
            .map(|read| (read.row.key_id.clone(), read))
            .collect()
    };
    let entries: Vec<(crate::model::RepoId, String)> = checked
        .iter()
        .map(|(stored, _)| (stored.row.repo_id, stored.row.id.clone()))
        .collect();
    let judgement = crate::evidence::witness::Judgement::load(db, &entries)?;
    Ok(checked
        .into_iter()
        .map(|(stored, checked)| {
            let witnessed_at =
                judgement.time(stored.row.repo_id, &stored.row.id, stored.row.recorded_at);
            record_message(
                &stored,
                checked.as_deref(),
                &keys,
                witnessed_at,
                with_envelope,
            )
        })
        .collect())
}

/// The subject digest key of a stored provenance envelope's payload,
/// without checking its signature: what an invalid record can still show.
pub(crate) fn unchecked_commit_key(envelope: &[u8]) -> Option<&'static str> {
    let envelope: reef_evidence::Envelope = serde_json::from_slice(envelope).ok()?;
    let payload = envelope.payload_bytes()?;
    let value: serde_json::Value = serde_json::from_slice(&payload).ok()?;
    let digest = value
        .get("subject")?
        .as_array()?
        .first()?
        .get("digest")?
        .as_object()?;
    if digest.len() != 1 {
        return None;
    }
    let key = digest.keys().next()?;
    match key.as_str() {
        "gitCommit" => Some("gitCommit"),
        "reefCommit" => Some("reefCommit"),
        _ => None,
    }
}

fn record_message(
    stored: &StoredProvenance,
    checked: Option<&Verified>,
    keys: &HashMap<String, ReadKey>,
    witnessed_at: Timestamp,
    with_envelope: bool,
) -> v1::ProvenanceRecord {
    let row = &stored.row;
    let recorded_at = Timestamp(row.recorded_at.0);
    let valid = checked.is_some_and(|checked| matches(stored, checked));
    let mut message = v1::ProvenanceRecord {
        id: row.id.clone(),
        envelope: if with_envelope {
            row.envelope.clone()
        } else {
            Vec::new()
        },
        ..v1::ProvenanceRecord::default()
    };
    message.set_signature(if valid {
        v1::SignatureCheck::Valid
    } else {
        v1::SignatureCheck::Invalid
    });
    let Some(checked) = checked else {
        if !valid {
            tracing::warn!(
                provenance_id = %row.id,
                "a stored provenance record does not verify; it reads as invalid"
            );
        }
        message.commit_id.clone_from(&row.commit_id);
        if let Some(key) = unchecked_commit_key(&row.envelope) {
            key.clone_into(&mut message.commit_digest);
        }
        message.recorded_at = Some(timestamp(recorded_at));
        message.identity = Some(unverified_identity(witnessed_at));
        return message;
    };
    let record = &checked.record;
    record.commit.as_str().clone_into(&mut message.commit_id);
    record.commit.key().clone_into(&mut message.commit_digest);
    message.change_id.clone_from(&record.change_id);
    message.tree_id = record
        .tree
        .as_ref()
        .map(|tree| tree.as_str().to_owned())
        .unwrap_or_default();
    message.workspace_id.clone_from(&record.workspace);
    message.session_id.clone_from(&record.session);
    message.sequence = record.sequence;
    message.kind.clone_from(&record.kind);
    message.agent = record.agent.clone().unwrap_or_default();
    let recorded_at = Timestamp(record.recorded_on_ms);
    message.recorded_at = Some(timestamp(recorded_at));
    let context = &record.context;
    message.context = Some(context_message(
        &DeclaredColumns {
            model: context.model.clone(),
            harness: context.harness.clone(),
            task: context.task.clone(),
            instruction_sha256: context.instruction_sha256.clone(),
            client_session: context.client_session.clone(),
        },
        context.declared_on_ms.map(Timestamp),
    ));
    message.key_id.clone_from(&checked.key_id);
    if !valid {
        tracing::warn!(
            provenance_id = %row.id,
            "a stored provenance record's index differs from its payload; it reads as invalid"
        );
        message.identity = Some(unverified_identity(witnessed_at));
        return message;
    }
    let read = keys.get(checked.key_id());
    let mut identity = key_identity(read, witnessed_at);
    let foreign = read
        .and_then(|read| read.certified.as_ref())
        .is_some_and(|certified| {
            certified.binding.custody != Custody::Daemon
                || certified.binding.session != record.session
        });
    if foreign {
        identity.set_status(v1::IdentityStatus::Invalid);
    }
    message.identity = Some(identity);
    message
}

#[cfg(test)]
mod tests {
    use reef_evidence::SigningKey;
    use reef_evidence::provenance::{Context, Record, sign};

    use super::verified;

    fn record() -> Record {
        Record {
            commit: reef_evidence::provenance::CommitDigest::git(&"a".repeat(40)).unwrap(),
            change_id: "b".repeat(32),
            tree: Some(reef_evidence::TreeDigest::git(&"c".repeat(40)).unwrap()),
            workspace: "d".repeat(16),
            kind: "snapshot".to_owned(),
            session: format!("ses_{}", "e".repeat(16)),
            sequence: 1,
            agent: Some("tester@host".to_owned()),
            recorded_on_ms: 1_700_000_000_000,
            context: Context::default(),
        }
    }

    /// A cached verdict is keyed by the public key as well as the envelope:
    /// the same envelope checked with another key is a miss.
    #[test]
    fn cached_verdict_is_keyed_by_the_public_key() {
        let key_a = SigningKey::from_seed(&[1; 32]).unwrap();
        let key_b = SigningKey::from_seed(&[2; 32]).unwrap();
        let envelope = sign(&key_a, &record()).unwrap().to_bytes();
        let key_a = key_a.public_key().spki();
        let key_b = key_b.public_key().spki();
        assert!(verified(&envelope, key_a).is_some());
        assert!(verified(&envelope, key_b).is_none());
        assert!(verified(&envelope, key_a).is_some());
    }
}
