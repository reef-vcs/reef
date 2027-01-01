//! The attestations of a store push (R4.03, ADR 0127 decision 11): the evidence about the
//! trees a store holds and the provenance of the commits it holds, each with its certificate
//! and witnesses.
//!
//! The ref has moved when this runs, so nothing here fails the push: what cannot be sent is
//! reported, and what is not yet sent stays owed to the remote for its next push. No mark is
//! written here.
//!
//! What is owed comes from two places. The commits a push sends are saved before they are
//! marked ([`owe_commits`]), since a later walk ends at a mark and would not find them again.
//! Rows added after that are found by their time ([`SeenRows`]). A clock set back and forward
//! again between two pushes can hide a row from that read; nothing sends it until the marks are
//! cleared and a push walks everything again, as PR 11's store reset will.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use reef_api::store::v1;
use reef_error::ErrorChain;
use reef_evidence::session::{IssuerKind, check_certificate};
use reef_evidence::sigstore::{TrustedRoot, check_sigstore_bundle};
use reef_evidence::witness::check_witness;
use reef_evidence::{KeyId, Verified, provenance, sha256_hex};
use reef_objects::{Object, ObjectId, decode};
use reef_pack::{CacheError, ObjectCache};
use reef_sync::{
    AttestationQuery, MAX_CHANGE_IDS, MAX_WITNESSES, NewAttestation, ObjectState, Repository,
    SyncError,
};

use crate::db::{AttestationKind, AuthorityRow, Db, DbError, OwedAttestation, SeenRows};
use crate::identity::read::{authority_of, read_keys};
use crate::model::{RepoId, Timestamp};

/// How far before the newest row already read a push reads again: a row is stamped before it
/// is committed, and two can share a millisecond.
const SEEN_WINDOW_MILLIS: i64 = 10 * 60 * 1000;
/// How many owed attestations are read and sent at a time.
const CHUNK: usize = 500;

/// What a push did with attestations.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SentAttestations {
    /// How many the store took.
    pub sent: usize,
    /// Those left out for good, and why: sending them again would be refused again.
    pub refused: Vec<RefusedAttestation>,
    /// Those sent without part of what is held here.
    pub omitted: Vec<OmittedPart>,
    /// How many are still to send. The next push of this remote goes on with them.
    pub owed: usize,
    /// Why this push stopped before it had sent everything.
    pub problem: Option<String>,
}

/// An attestation that was not sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusedAttestation {
    /// SHA-256 of its envelope.
    pub id: String,
    /// The reason.
    pub why: String,
}

/// Something held here that did not go with its attestation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OmittedPart {
    /// SHA-256 of the attestation's envelope.
    pub id: String,
    /// What was left out.
    pub part: Part,
}

/// A part of an attestation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Part {
    /// The certificate: the one recorded here does not verify.
    UnverifiedCertificate,
    /// The certificate: the store holds another for this attestation.
    HeldCertificate {
        /// Its issuer is one this daemon trusts. Otherwise the attestation counts as
        /// uncertified to it.
        trusted: bool,
    },
    /// Witnesses, beyond the 16 one attestation holds.
    Witnesses {
        /// How many.
        count: usize,
    },
    /// Change ids, beyond the 64 one attestation holds.
    ChangeIds {
        /// How many.
        count: usize,
    },
}

#[derive(Debug, thiserror::Error)]
pub(super) enum AttestError {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error("read the object cache")]
    Cache(#[from] CacheError),
    #[error(transparent)]
    Store(#[from] SyncError),
    /// Another push of the remote found the store gone back, or the remote was removed.
    #[error("the store remote was stopped or removed during the push")]
    Stopped,
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// The object a 64-digit column names; `None` for a git id or a damaged column.
fn object_id(text: &str) -> Option<ObjectId> {
    let bytes: Option<Vec<u8>> = (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect();
    ObjectId::from_bytes(&bytes?).ok()
}

fn is_change_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

type Owed = BTreeMap<(AttestationKind, String), BTreeSet<String>>;

fn owed_rows(owed: Owed) -> Vec<OwedAttestation> {
    owed.into_iter()
        .map(|((kind, id), change_ids)| OwedAttestation {
            kind,
            id,
            change_ids,
        })
        .collect()
}

/// Saves as owed to `remote` the provenance of `commits`, which the store now holds, and the
/// evidence about their trees. Returns those commits and trees.
///
/// Nothing of a commit's files is read: they may not be on this machine.
pub(super) fn owe_commits(
    db: &Db,
    cache: &ObjectCache,
    repo: RepoId,
    remote: &str,
    commits: &[ObjectId],
) -> Result<HashSet<ObjectId>, AttestError> {
    let mut owed = Owed::new();
    let mut held = HashSet::new();
    for &id in commits {
        let encoding = cache
            .get(&id)?
            .ok_or(CacheError::Absent { id, referrer: None })?;
        let Object::Commit(commit) = decode(&encoding).map_err(CacheError::from)? else {
            continue;
        };
        // A conflicted commit has several trees, and no evidence is about one of them.
        let tree = match commit.trees.as_slice() {
            [tree] => Some(*tree),
            _ => None,
        };
        held.insert(id);
        held.extend(tree);
        let change = hex(&commit.change_id);
        let (evidence, record) =
            db.attestation_ids_of(repo, &id.hex(), tree.map(|tree| tree.hex()).as_deref())?;
        let evidence = evidence
            .into_iter()
            .map(|id| (AttestationKind::Evidence, id));
        for row in evidence.chain(record.map(|id| (AttestationKind::Provenance, id))) {
            owed.entry(row).or_default().insert(change.clone());
        }
    }
    if !owed.is_empty() {
        db.owe_attestations(repo, remote, &owed_rows(owed), None)?;
    }
    Ok(held)
}

/// A row read by its time, and what the store must hold for it to be sent.
struct Candidate {
    /// Names the table and row in [`SeenRows::window`].
    key: String,
    time: i64,
    row: (AttestationKind, String),
    change_id: Option<String>,
    needs: Vec<ObjectId>,
}

/// The rows read from one time on.
struct Found {
    /// Those not handled yet whose objects this machine knows a store holds.
    due: Vec<Candidate>,
    /// The newest time read that is not ahead of the clock.
    newest: Option<i64>,
}

/// The attestation step of one push.
pub(super) struct Step<'a> {
    pub(super) db: &'a Arc<Db>,
    pub(super) repo: RepoId,
    pub(super) remote: &'a str,
    pub(super) repository: &'a Repository,
    pub(super) cache: &'a ObjectCache,
    /// The root Sigstore bundles are checked against; `None` when keyless keys are off.
    pub(super) sigstore: Option<Arc<TrustedRoot>>,
    pub(super) report: &'a Mutex<SentAttestations>,
}

/// One attestation about to be sent.
struct Entry {
    owed: OwedAttestation,
    row: NewAttestation,
    omitted: Vec<Part>,
}

impl Step<'_> {
    fn report(&self, change: impl FnOnce(&mut SentAttestations)) {
        change(&mut self.report.lock().unwrap_or_else(PoisonError::into_inner));
    }

    /// Finds the rows added since the last push, then sends everything owed. `held` are the
    /// commits and trees this push showed the store to hold.
    pub(super) async fn run(&self, held: &HashSet<ObjectId>) -> Result<(), AttestError> {
        let remote = self.db.store_remote(self.repo, self.remote)?;
        if remote.is_none_or(|row| row.stopped.is_some()) {
            return Err(AttestError::Stopped);
        }
        self.find_new(held).await?;
        self.send().await
    }

    /// Reads the rows from `from` on that are not in `window`.
    fn read_rows(
        &self,
        from: i64,
        window: &BTreeMap<String, i64>,
        held: &HashSet<ObjectId>,
    ) -> Result<Found, AttestError> {
        let mut rows = Vec::new();
        for evidence in self.db.evidence_added_since(self.repo, from)? {
            // The empty tree is never uploaded, so no mark says a store has it: its evidence
            // goes with a commit.
            let tree = object_id(&evidence.tree_id).filter(|&tree| tree != ObjectId::EMPTY_TREE);
            rows.push(Candidate {
                key: format!("e:{}", evidence.id),
                time: evidence.added_at,
                row: (AttestationKind::Evidence, evidence.id),
                change_id: None,
                needs: tree.into_iter().collect(),
            });
        }
        for link in self.db.evidence_links_since(self.repo, from)? {
            let needs = match (object_id(&link.tree_id), object_id(&link.commit_id)) {
                (Some(ObjectId::EMPTY_TREE), Some(commit)) => vec![commit],
                (Some(tree), Some(commit)) => vec![tree, commit],
                _ => Vec::new(),
            };
            rows.push(Candidate {
                key: format!("l:{}:{}", link.evidence_id, link.change_id),
                time: link.linked_at,
                row: (AttestationKind::Evidence, link.evidence_id),
                change_id: Some(link.change_id),
                needs,
            });
        }
        for record in self.db.provenance_recorded_since(self.repo, from)? {
            rows.push(Candidate {
                key: format!("p:{}", record.id),
                time: record.recorded_at,
                row: (AttestationKind::Provenance, record.id),
                change_id: Some(record.change_id),
                needs: object_id(&record.commit_id).into_iter().collect(),
            });
        }
        // Read after the rows, so that one stamped meanwhile is not ahead of it.
        let now = Timestamp::now().0;
        let newest = rows.iter().map(|row| row.time).filter(|&t| t <= now).max();
        let mut due = Vec::new();
        'rows: for row in rows {
            if window.contains_key(&row.key) || row.needs.is_empty() {
                continue;
            }
            for id in &row.needs {
                if !held.contains(id) && !self.cache.stat(id)?.is_some_and(|stat| stat.on_store) {
                    continue 'rows;
                }
            }
            due.push(row);
        }
        Ok(Found { due, newest })
    }

    /// Queues the evidence and provenance added since the last read whose objects the store
    /// holds, and saves how far that read got, in one transaction.
    async fn find_new(&self, held: &HashSet<ObjectId>) -> Result<(), AttestError> {
        let seen = self.db.attestations_seen(self.repo, self.remote)?;
        let now = Timestamp::now().0;
        // A saved time or a row ahead of the clock: it was set back, and newer rows may bear
        // older times. Everything is read once; what that queues joins the window.
        let set_back = seen.since > now;
        let from = if set_back {
            i64::MIN
        } else {
            seen.since.saturating_sub(SEEN_WINDOW_MILLIS)
        };
        let mut found = self.read_rows(from, &seen.window, held)?;
        let now = Timestamp::now().0;
        if !set_back && found.due.iter().any(|row| row.time > now) {
            found = self.read_rows(i64::MIN, &seen.window, held)?;
        }

        // A mark says some store holds the object. This one is asked, so that nothing about
        // what only another remote has goes to it.
        let unknown: BTreeSet<ObjectId> = found
            .due
            .iter()
            .flat_map(|row| &row.needs)
            .filter(|id| !held.contains(id))
            .copied()
            .collect();
        let unknown: Vec<ObjectId> = unknown.into_iter().collect();
        let states = self.repository.check_objects(&unknown).await?;
        let lacking: HashSet<ObjectId> = unknown
            .into_iter()
            .zip(states)
            .filter(|(_, state)| *state != ObjectState::Complete)
            .map(|(id, _)| id)
            .collect();

        let mut owed = Owed::new();
        let mut window = seen.window.clone();
        for row in found.due {
            window.insert(row.key, row.time);
            if row.needs.iter().any(|id| lacking.contains(id)) {
                continue;
            }
            owed.entry(row.row)
                .or_default()
                .extend(row.change_id.filter(|id| is_change_id(id)));
        }
        let kept = Some(seen.since).filter(|&since| since <= now);
        let since = kept.max(found.newest).unwrap_or(0);
        window.retain(|_, time| *time >= since.saturating_sub(SEEN_WINDOW_MILLIS));
        let next = SeenRows { since, window };
        if !owed.is_empty() || next != seen {
            self.db
                .owe_attestations(self.repo, self.remote, &owed_rows(owed), Some(&next))?;
        }
        Ok(())
    }

    /// Takes `owed` off the list.
    fn settle(&self, owed: &[OwedAttestation]) -> Result<(), DbError> {
        self.db.settle_attestations(self.repo, self.remote, owed)?;
        self.report(|report| report.owed = report.owed.saturating_sub(owed.len()));
        Ok(())
    }

    fn refuse(&self, owed: &OwedAttestation, why: String) -> Result<(), DbError> {
        tracing::warn!(
            store_remote = %self.remote,
            attestation = %owed.id,
            why = %why,
            "an attestation is left out of the store push"
        );
        self.report(|report| {
            report.refused.push(RefusedAttestation {
                id: owed.id.clone(),
                why,
            });
        });
        self.settle(std::slice::from_ref(owed))
    }

    async fn send(&self) -> Result<(), AttestError> {
        let mut owed = self.db.owed_attestations(self.repo, self.remote)?;
        self.report(|report| report.owed = owed.len());
        if owed.is_empty() {
            return Ok(());
        }
        // The store takes one list of change ids a call.
        owed.sort_by(|a, b| a.change_ids.cmp(&b.change_ids));
        for chunk in owed.chunks(CHUNK) {
            let entries = self.load(chunk)?;
            let rows: Vec<NewAttestation> = entries.iter().map(|entry| entry.row.clone()).collect();
            let plan = self.repository.attestation_batches(&rows);
            let mut entries: Vec<Option<Entry>> = entries.into_iter().map(Some).collect();
            for row in plan.too_large {
                if let Some(entry) = entries[row].take() {
                    let limit = plan.max_bytes;
                    self.refuse(
                        &entry.owed,
                        format!("it is over the store's limit of {limit} bytes a call"),
                    )?;
                }
            }
            for batch in plan.batches {
                let batch = batch
                    .into_iter()
                    .filter_map(|row| entries[row].take())
                    .collect();
                self.put(batch).await?;
            }
        }
        Ok(())
    }

    /// Sends one batch. The call is all or nothing, so what is refused is dropped, or sent
    /// again without the part refused.
    async fn put(&self, mut batch: Vec<Entry>) -> Result<(), AttestError> {
        let mut listed = false;
        while !batch.is_empty() {
            let rows: Vec<NewAttestation> = batch.iter().map(|entry| entry.row.clone()).collect();
            let (at, code, why) = match self.repository.put_attestations(&rows).await {
                Ok(_) => break,
                Err(SyncError::AttestationRefused { row, code, why }) if row < batch.len() => {
                    (row, code, why)
                }
                Err(error) => return Err(error.into()),
            };
            let attestation = &batch[at].row.attestation;
            if code == "certificate_held" && !attestation.certificate.is_empty() {
                if !listed {
                    listed = true;
                    self.drop_held_certificates(&mut batch).await?;
                }
                // Another writer's put can land between the listing and this one.
                if !batch[at].row.attestation.certificate.is_empty() {
                    drop_certificate(&mut batch[at], Part::HeldCertificate { trusted: false });
                }
            } else if code == "witnesses" && !attestation.witnesses.is_empty() {
                let entry = &mut batch[at];
                let count = entry.row.attestation.witnesses.len();
                entry.row.attestation.witnesses.clear();
                entry.omitted.push(Part::Witnesses { count });
            } else {
                let entry = batch.remove(at);
                self.refuse(&entry.owed, format!("{code}: {why}"))?;
            }
        }
        if batch.is_empty() {
            return Ok(());
        }
        let sent = batch.len();
        let omitted: Vec<OmittedPart> = batch
            .iter()
            .flat_map(|entry| {
                entry.omitted.iter().map(|&part| OmittedPart {
                    id: entry.owed.id.clone(),
                    part,
                })
            })
            .collect();
        for left in &omitted {
            tracing::warn!(
                store_remote = %self.remote,
                attestation = %left.id,
                part = ?left.part,
                "an attestation went to the store without a part of it"
            );
        }
        self.report(|report| {
            report.sent += sent;
            report.omitted.extend(omitted);
        });
        let owed: Vec<OwedAttestation> = batch.into_iter().map(|entry| entry.owed).collect();
        self.settle(&owed)?;
        Ok(())
    }

    /// Lists the batch's attestations and takes off each certificate the store holds another
    /// for.
    async fn drop_held_certificates(&self, batch: &mut [Entry]) -> Result<(), AttestError> {
        let query = AttestationQuery {
            ids: batch.iter().map(|entry| entry.owed.id.clone()).collect(),
            ..AttestationQuery::default()
        };
        let held = self.repository.list_attestations(query).await?;
        let authorities = self.db.authorities()?;
        for stored in held {
            let held = &stored.attestation;
            if held.certificate.is_empty() {
                continue;
            }
            for entry in batch.iter_mut() {
                if entry.owed.id == stored.id && differs(&entry.row.attestation, held) {
                    let trusted = self.trusts(held, &authorities);
                    drop_certificate(entry, Part::HeldCertificate { trusted });
                }
            }
        }
        Ok(())
    }

    /// Whether the certificate of `held`, which the store took from some writer, is from an
    /// issuer this daemon trusts and binds the attestation's key.
    fn trusts(&self, held: &v1::Attestation, authorities: &[AuthorityRow]) -> bool {
        if held.issuer_public_key.is_empty() {
            return self.sigstore.as_deref().is_some_and(|root| {
                check_sigstore_bundle(&held.certificate, root)
                    .is_ok_and(|certified| certified.public_key.spki() == held.public_key)
            });
        }
        let lookup = |id: &KeyId| {
            authorities
                .iter()
                .find(|row| {
                    row.id == id.as_str()
                        && row.kind == IssuerKind::ReefDaemon.as_str()
                        && row.revocation.is_none()
                })
                .and_then(authority_of)
        };
        check_certificate(&held.certificate, &lookup)
            .is_ok_and(|certified| certified.binding.public_key.spki() == held.public_key)
    }

    /// The owed rows as they are sent. One that is gone is settled, and one that cannot be sent
    /// is refused here.
    fn load(&self, owed: &[OwedAttestation]) -> Result<Vec<Entry>, AttestError> {
        let mut rows = Vec::new();
        for one in owed {
            if let Some(row) = self.db.signed_row(self.repo, one.kind, &one.id)? {
                rows.push((one, row));
                continue;
            }
            tracing::info!(
                attestation = %one.id,
                "an attestation was removed here before it was sent"
            );
            self.settle(std::slice::from_ref(one))?;
        }
        let keys: BTreeSet<&str> = rows.iter().map(|(_, row)| row.key_id.as_str()).collect();
        let certificates = self.certificates(&keys.into_iter().collect::<Vec<_>>())?;
        let authorities = self.db.authorities()?;

        let mut entries = Vec::new();
        for (one, row) in rows {
            let Some(public_key) = row.public_key else {
                self.refuse(one, "its signing key is not recorded here".to_owned())?;
                continue;
            };
            let checked =
                match one.kind {
                    AttestationKind::Evidence => Verified::check(&row.envelope, &public_key)
                        .map(|verified| verified.canonical),
                    AttestationKind::Provenance => provenance::check(&row.envelope, &public_key)
                        .map(|checked| checked.canonical),
                };
            if !checked.is_ok_and(|canonical| {
                canonical == row.envelope && sha256_hex(&canonical) == one.id
            }) {
                self.refuse(one, "its stored envelope does not verify".to_owned())?;
                continue;
            }
            let mut omitted = Vec::new();
            let (certificate, issuer_public_key) = match certificates.get(&row.key_id) {
                Some(Some(certificate)) => certificate.clone(),
                Some(None) => {
                    omitted.push(Part::UnverifiedCertificate);
                    Default::default()
                }
                None => Default::default(),
            };
            let (witnesses, beyond) = self.witnesses(&one.id, &authorities)?;
            if beyond > 0 {
                omitted.push(Part::Witnesses { count: beyond });
            }
            let mut change_ids: Vec<String> = one.change_ids.iter().cloned().collect();
            if change_ids.len() > MAX_CHANGE_IDS {
                let count = change_ids.len() - MAX_CHANGE_IDS;
                change_ids.truncate(MAX_CHANGE_IDS);
                omitted.push(Part::ChangeIds { count });
            }
            entries.push(Entry {
                owed: one.clone(),
                row: NewAttestation {
                    attestation: v1::Attestation {
                        envelope: row.envelope,
                        public_key,
                        certificate,
                        issuer_public_key,
                        witnesses,
                    },
                    change_ids,
                },
                omitted,
            });
        }
        Ok(entries)
    }

    /// The certificate and issuer key of each of `keys` that has a session key: `None` for one
    /// whose certificate does not verify.
    #[expect(clippy::type_complexity, reason = "two byte strings, used once")]
    fn certificates(
        &self,
        keys: &[&str],
    ) -> Result<HashMap<String, Option<(Vec<u8>, Vec<u8>)>>, DbError> {
        let rows = self.db.session_keys_by_id(keys)?;
        let authorities = self.db.authorities()?;
        Ok(read_keys(self.db, rows, self.sigstore.as_deref())?
            .into_iter()
            .map(|read| {
                let issuer = read.certified.as_ref().and_then(|certified| {
                    let id = certified.binding.issuer.key_id.as_str();
                    let authority = authorities.iter().find(|row| row.id == id)?;
                    Some(authority.public_key.clone())
                });
                // A Sigstore bundle names its own issuer.
                let issuer = issuer.or_else(|| read.keyless.as_ref().map(|_| Vec::new()));
                let certificate = issuer.map(|issuer| (read.row.certificate, issuer));
                (read.row.key_id, certificate)
            })
            .collect())
    }

    /// The witnesses of `id` to send, and how many more there are. This daemon's own come
    /// first, its current authority's before the others, then the earliest.
    fn witnesses(
        &self,
        id: &str,
        authorities: &[AuthorityRow],
    ) -> Result<(Vec<v1::Witness>, usize), DbError> {
        let mut witnesses = Vec::new();
        for stored in self.db.stored_witnesses(self.repo, id)? {
            let checked = match check_witness(&stored.envelope, &stored.public_key, id) {
                Ok(checked) => checked,
                Err(error) => {
                    tracing::warn!(
                        attestation = %id,
                        error = %ErrorChain(&error),
                        "a stored witness does not verify; not sent"
                    );
                    continue;
                }
            };
            let own = authorities.iter().find(|row| {
                row.id == checked.key_id() && row.kind == IssuerKind::ReefDaemon.as_str()
            });
            let rank = match own {
                Some(row) if row.retired_at.is_none() => 0,
                Some(_) => 1,
                None => 2,
            };
            witnesses.push((
                rank,
                v1::Witness {
                    envelope: stored.envelope,
                    public_key: stored.public_key,
                },
            ));
        }
        // Stable: within a rank, the earliest first.
        witnesses.sort_by_key(|&(rank, _)| rank);
        let beyond = witnesses.len().saturating_sub(MAX_WITNESSES);
        let witnesses = witnesses.into_iter().take(MAX_WITNESSES);
        Ok((witnesses.map(|(_, witness)| witness).collect(), beyond))
    }
}

fn drop_certificate(entry: &mut Entry, part: Part) {
    entry.row.attestation.certificate.clear();
    entry.row.attestation.issuer_public_key.clear();
    entry.omitted.push(part);
}

/// Whether the store would refuse `ours` beside `held`, by its rule: the same issuer key and
/// the same bytes, or for a Sigstore bundle, which has no canonical form, the same JSON.
fn differs(ours: &v1::Attestation, held: &v1::Attestation) -> bool {
    let json = |bytes: &[u8]| serde_json::from_slice::<serde_json::Value>(bytes).ok();
    !ours.certificate.is_empty()
        && (ours.issuer_public_key != held.issuer_public_key
            || (ours.certificate != held.certificate
                && !(ours.issuer_public_key.is_empty()
                    && json(&ours.certificate) == json(&held.certificate))))
}
