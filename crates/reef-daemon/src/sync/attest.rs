//! The attestations of a store push (R4.03, ADR 0127 decision 11): the evidence and provenance
//! of the commits the push adds to its remote, each with its certificate and witnesses.
//!
//! The ref has moved when this runs, so nothing here fails the push: what cannot be sent is
//! reported, and what is not yet sent stays owed to the remote. A push saves what it owes
//! ([`Step::owe`]) and the remote's task sends it (`sender`).
//!
//! A push adds what the new commit and the remote's bookmarks reach that no head does
//! ([`Step::owe`]). A head is, for each ref of the remote, the commit this daemon has owed
//! attestations up to. The view's bookmarks do not say it: another daemon on the repository, or
//! an import, moves them too. The heads are saved with what they owe, in one transaction and
//! before the view records the push, so a push cut anywhere finds the same commits again.
//!
//! A row added after its commit was owed is found by its time ([`SeenRows`]): a link's, a job's
//! acceptance, a record's. Evidence that names only a tree goes with a commit that has the tree.
//! A clock set back by more than the window is noticed by a pass made while it is that far behind
//! the highest reading of an earlier one; set back and passed again between two passes, it can
//! hide a row.
//!
//! No mark is read or written, and no store is asked what it holds.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::LocalBoxFuture;
use reef_api::store::v1;
use reef_error::ErrorChain;
use reef_evidence::session::{Actor, IssuerKind, check_certificate};
use reef_evidence::sigstore::{TrustedRoot, check_sigstore_bundle};
use reef_evidence::witness::check_witness;
use reef_evidence::{KeyId, Outcome, Verified, provenance, sha256_hex};
use reef_lib::jj::push::PushError as IndexError;
use reef_lib::jj::remote_view::{changes_reached, held_of, reached_by, remote_range};
use reef_lib::jj::{OpenError, ReadonlyRepo};
use reef_objects::ObjectId;
use reef_sync::{
    AttestationQuery, MAX_CHANGE_IDS, MAX_WITNESSES, NewAttestation, RefKey, Repository, SyncError,
};
use tonic::Code;

use crate::db::{
    AttestationKind, AuthorityRow, CommitSource, Db, DbError, EvidenceChange, HeadsUpdate,
    NamedCommit, OwedAttestation, SeenRows, StoreRemoteRow,
};
use crate::identity::read::{authority_of, read_keys};
use crate::model::{RepoId, Timestamp};
use crate::repo::{RepoHandle, RepoThreadError};

/// How far before the newest row already read a push reads again: a row is stamped before it
/// is committed, and two can share a millisecond.
const SEEN_WINDOW_MILLIS: i64 = 10 * 60 * 1000;
/// How many owed attestations are read and sent at a time.
const CHUNK: usize = 500;
/// How many rows are read at a time when looking for new ones.
const PAGE: usize = 10_000;
/// How long the sender gives one call to the store, its retries included.
pub(super) const CALL_BUDGET: Duration = Duration::from_secs(10);

/// What a push did with attestations.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SentAttestations {
    /// How many the store took.
    pub sent: usize,
    /// Those left out for good, and why: sending them again would be refused again.
    pub refused: Vec<RefusedAttestation>,
    /// Those the store refused with their whole call, for a reason that is about the request.
    /// They stay owed, and the next push sends them again.
    pub held_back: Vec<RefusedAttestation>,
    /// Those sent without part of what is held here.
    pub omitted: Vec<OmittedPart>,
    /// How many are still to send to this remote.
    pub owed: usize,
    /// They are still being sent: the push stopped waiting for them.
    pub sending: bool,
    /// Why not everything was sent.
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
    /// The certificate: the one recorded here does not verify, or is a Sigstore bundle while
    /// keyless keys are off, and then the attestation stays owed until they are on.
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
    /// Change ids the attestation has no room for: it holds at most 64.
    ChangeIds {
        /// How many.
        count: usize,
    },
}

#[derive(Debug, thiserror::Error)]
pub(super) enum AttestError {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Thread(#[from] RepoThreadError),
    #[error("load the repository")]
    Load(#[source] OpenError),
    #[error("walk the repository's commits")]
    Index(#[source] IndexError),
    #[error(transparent)]
    Store(#[from] SyncError),
    /// A push of the remote found the store gone back, or the remote was removed.
    #[error("the store remote was stopped or removed")]
    Stopped,
    /// A call got no answer within [`CALL_BUDGET`].
    #[error("the store did not answer within {} seconds", CALL_BUDGET.as_secs())]
    Silent,
}

/// `call`, given up after `budget`, with whatever it was retrying.
pub(super) async fn within<T>(
    budget: Duration,
    call: impl Future<Output = T>,
) -> Result<T, AttestError> {
    tokio::time::timeout(budget, call)
        .await
        .map_err(|_| AttestError::Silent)
}

/// Whether `error` is about the one request: the store refused or garbled this call, and
/// another can still go through. Anything about the connection, the credential or the
/// repository is not.
fn about_request(error: &SyncError) -> bool {
    match error {
        SyncError::Invalid(_) | SyncError::Protocol(_) => true,
        SyncError::Refused(refusal) => {
            refusal.reason != reef_api::error::REPOSITORY_NOT_FOUND
                && matches!(
                    refusal.code,
                    Code::InvalidArgument
                        | Code::FailedPrecondition
                        | Code::OutOfRange
                        | Code::Aborted
                        | Code::Internal
                        | Code::Unknown
                )
        }
        _ => false,
    }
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

/// What names `row` of `table` in [`SeenRows::window`].
fn window_key(table: &str, row: &NamedCommit) -> String {
    format!("{table}:{}:{}", row.id, row.row)
}

/// The commits saved heads name.
fn commits_of(heads: Option<&BTreeMap<String, String>>) -> Vec<ObjectId> {
    heads
        .into_iter()
        .flat_map(BTreeMap::values)
        .filter_map(|id| object_id(id))
        .collect()
}

/// The heads after a push that moves `pushed` to `new`, from `heads` before it, with the
/// remote's `bookmarks` as the view has them.
///
/// The bookmarks' heads follow the view, and one whose bookmark is gone is dropped. A change
/// ref's head is dropped once its change is under a bookmark, or its commit is no longer held
/// here, which bounds them to the changes pushed and not landed.
async fn heads_after(
    repo: &ReadonlyRepo,
    heads: &BTreeMap<String, String>,
    bookmarks: &[(String, ObjectId)],
    pushed: &RefKey,
    new: ObjectId,
) -> Result<HeadsUpdate, IndexError> {
    // A conflicted bookmark has a head for each side: no ref's name holds a line break.
    let mut set: BTreeMap<String, ObjectId> = BTreeMap::new();
    for (side, (name, target)) in bookmarks.iter().enumerate() {
        let key = RefKey::Bookmark(name.clone());
        if key == *pushed {
            continue;
        }
        let mut label = key.label();
        if set.contains_key(&label) {
            label = format!("{label}\n{side}");
        }
        set.insert(label, *target);
    }
    set.insert(pushed.label(), new);
    let under: Vec<ObjectId> = set
        .iter()
        .filter(|(label, _)| label.starts_with("bookmark:"))
        .map(|(_, &target)| target)
        .collect();

    let held = held_of(repo, &commits_of(Some(heads))).await?;
    let changes: Vec<String> = heads
        .keys()
        .filter_map(|label| label.strip_prefix("change:"))
        .map(str::to_owned)
        .collect();
    let landed = changes_reached(repo, &under, &changes).await?;
    let remove = heads
        .iter()
        .filter(|(label, id)| match label.strip_prefix("change:") {
            Some(change) => {
                landed.contains(change) || !object_id(id).is_some_and(|id| held.contains(&id))
            }
            None => !set.contains_key(*label),
        })
        .map(|(label, _)| label.clone())
        .collect();
    Ok(HeadsUpdate {
        from_saved: false,
        set: set
            .into_iter()
            .map(|(label, id)| (label, id.hex()))
            .collect(),
        remove,
    })
}

/// What reading the rows from one time on found.
struct Found {
    /// The newest time read that is not ahead of the clock.
    newest: Option<i64>,
    /// A row due is ahead of the clock by more than the window.
    ahead: bool,
    /// The keys of the rows queued, with their times.
    queued: BTreeMap<String, i64>,
}

/// What a step does to the report of each push waiting for it.
pub(super) type Report<'a> = dyn Fn(&dyn Fn(&mut SentAttestations)) + Sync + 'a;

/// The attestations of one store remote.
pub(super) struct Step<'a> {
    pub(super) db: &'a Arc<Db>,
    pub(super) repo: RepoId,
    pub(super) remote: &'a str,
    pub(super) handle: &'a RepoHandle,
    /// The root Sigstore bundles are checked against; `None` when keyless keys are off.
    pub(super) sigstore: Option<Arc<TrustedRoot>>,
    pub(super) report: &'a Report<'a>,
}

/// The change ids to send `owed` with, of `links` to commits the remote was given: `None` when
/// its stored envelope does not verify, or is not the one its id names. `human` says a person's
/// key signed it.
fn change_ids_of(
    owed: &OwedAttestation,
    envelope: &[u8],
    public_key: &[u8],
    links: &[EvidenceChange],
    human: bool,
) -> Option<BTreeSet<String>> {
    let (canonical, change_ids) = match owed.kind {
        AttestationKind::Evidence => {
            let verified = Verified::check(envelope, public_key).ok()?;
            // A person's pass is about the diff they read, so only the change the add that
            // stored it named goes with it (ADR 0112).
            let persons_pass = verified.index.result == Outcome::Pass && human;
            let change_ids = links
                .iter()
                .filter(|link| link.first_add || !persons_pass)
                .map(|link| link.change_id.clone())
                .collect();
            (verified.canonical, change_ids)
        }
        AttestationKind::Provenance => {
            let checked = provenance::check(envelope, public_key).ok()?;
            let change_id = checked.record.change_id;
            (checked.canonical, BTreeSet::from([change_id]))
        }
    };
    (canonical == envelope && sha256_hex(&canonical) == owed.id).then_some(change_ids)
}

/// What the daemon knows of a signing key that has a session.
struct Signer {
    /// The certificate and its issuer's key; `None` when it does not verify here.
    certificate: Option<(Vec<u8>, Vec<u8>)>,
    /// Its actor is a person.
    human: bool,
    /// A Sigstore key while keyless keys are off.
    keyless_off: bool,
}

/// One attestation about to be sent.
struct Entry {
    owed: OwedAttestation,
    row: NewAttestation,
    omitted: Vec<Part>,
    /// It stays owed once sent, for the certificate it went without.
    keep: bool,
}

impl Step<'_> {
    fn report(&self, change: impl Fn(&mut SentAttestations)) {
        (self.report)(&change);
    }

    /// The remote's row, while it is there and not stopped.
    pub(super) fn present(&self) -> Result<StoreRemoteRow, AttestError> {
        self.db
            .store_remote(self.repo, self.remote)?
            .filter(|row| row.stopped.is_none())
            .ok_or(AttestError::Stopped)
    }

    async fn on_repository<T: Send + 'static>(
        &self,
        work: impl FnOnce(Arc<ReadonlyRepo>) -> LocalBoxFuture<'static, Result<T, IndexError>>
        + Send
        + 'static,
    ) -> Result<T, AttestError> {
        self.handle
            .call_async(move |head| {
                async move {
                    let repo = head.refresh().await.map_err(AttestError::Load)?;
                    work(repo).await.map_err(AttestError::Index)
                }
                .boxed_local()
            })
            .await?
    }

    /// Saves as owed the provenance and evidence of the commits a push of `pushed` to `new`
    /// adds to the remote, and the heads it owes up to. It runs before the view records the
    /// push. Nothing of a commit's files is read: they may not be on this machine.
    pub(super) async fn owe(&self, pushed: &RefKey, new: ObjectId) -> Result<(), AttestError> {
        let saved = self.db.attestation_heads(self.repo, self.remote)?;
        let from_saved = saved.is_some();
        let (remote, pushed) = (self.remote.to_owned(), pushed.clone());
        let (commits, mut update) = self
            .on_repository(move |repo| {
                async move {
                    let heads = saved.unwrap_or_default();
                    let range =
                        remote_range(&repo, &remote, new, &commits_of(Some(&heads))).await?;
                    let update = heads_after(&repo, &heads, &range.bookmarks, &pushed, new).await?;
                    Ok((range.commits, update))
                }
                .boxed_local()
            })
            .await?;
        update.from_saved = from_saved;
        let mut rows = BTreeSet::new();
        for commit in commits {
            let tree = commit.tree.map(|tree| tree.hex());
            let (evidence, record) =
                self.db
                    .attestation_ids_of(self.repo, &commit.id.hex(), tree.as_deref())?;
            rows.extend(
                evidence
                    .into_iter()
                    .map(|id| (AttestationKind::Evidence, id)),
            );
            rows.extend(record.map(|id| (AttestationKind::Provenance, id)));
        }
        let rows: Vec<(AttestationKind, String)> = rows.into_iter().collect();
        self.db
            .owe_attestations(self.repo, self.remote, &rows, Some(&update), None)?;
        Ok(())
    }

    /// Those of `commits` the remote was given: the ones a head reaches.
    async fn given(&self, commits: Vec<ObjectId>) -> Result<HashSet<ObjectId>, AttestError> {
        if commits.is_empty() {
            return Ok(HashSet::new());
        }
        let heads = commits_of(self.db.attestation_heads(self.repo, self.remote)?.as_ref());
        self.on_repository(move |repo| {
            async move { reached_by(&repo, &heads, &commits).await }.boxed_local()
        })
        .await
    }

    /// Reads the rows written from `from` on, a page at a time, and queues those not in
    /// `window` whose commit the remote was given. Only what is due is kept.
    async fn read_rows(
        &self,
        from: i64,
        window: &BTreeMap<String, i64>,
    ) -> Result<Found, AttestError> {
        let mut found = Found {
            newest: None,
            ahead: false,
            queued: BTreeMap::new(),
        };
        let sources = [
            (CommitSource::Links, "l", AttestationKind::Evidence),
            (CommitSource::Jobs, "j", AttestationKind::Evidence),
            (CommitSource::Records, "p", AttestationKind::Provenance),
        ];
        for (source, table, kind) in sources {
            let mut last: Option<NamedCommit> = None;
            loop {
                let mut page =
                    self.db
                        .named_commits(source, self.repo, from, last.as_ref(), PAGE)?;
                if page.is_empty() {
                    break;
                }
                // Read after the rows, so that one stamped meanwhile is not ahead of it.
                let now = Timestamp::now().0;
                let newest = page.iter().map(|row| row.at).filter(|&at| at <= now).max();
                found.newest = found.newest.max(newest);
                last = page.last().map(|row| NamedCommit {
                    id: row.id.clone(),
                    row: row.row.clone(),
                    commit_id: String::new(),
                    at: row.at,
                });
                let full = page.len() == PAGE;
                page.retain(|row| !window.contains_key(&window_key(table, row)));
                let commits = page.iter().filter_map(|row| object_id(&row.commit_id));
                let given = self.given(commits.collect()).await?;
                page.retain(|row| {
                    object_id(&row.commit_id).is_some_and(|commit| given.contains(&commit))
                });
                found.ahead |= page
                    .iter()
                    .any(|row| row.at > now.saturating_add(SEEN_WINDOW_MILLIS));
                let mut rows = Vec::with_capacity(page.len());
                for row in page {
                    found.queued.insert(window_key(table, &row), row.at);
                    rows.push((kind, row.id));
                }
                self.db
                    .owe_attestations(self.repo, self.remote, &rows, None, None)?;
                // What is too old to stay in the window need not be held meanwhile.
                if found.queued.len() > 2 * PAGE {
                    let from = found.newest.unwrap_or(0) - SEEN_WINDOW_MILLIS;
                    found.queued.retain(|_, at| *at >= from);
                }
                if !full {
                    break;
                }
            }
        }
        Ok(found)
    }

    /// Queues the evidence and provenance added since the last read about commits the remote
    /// was given, and then saves how far that read got.
    pub(super) async fn find_new(&self) -> Result<(), AttestError> {
        let seen = self.db.attestations_seen(self.repo, self.remote)?;
        // A clock far behind its highest reading, or a row far ahead of it, was set back, and
        // newer rows may bear older times. Everything is read once.
        let set_back = Timestamp::now().0 < seen.clock.saturating_sub(SEEN_WINDOW_MILLIS);
        let from = if set_back {
            i64::MIN
        } else {
            seen.since.saturating_sub(SEEN_WINDOW_MILLIS)
        };
        let mut found = self.read_rows(from, &seen.window).await?;
        if !set_back && found.ahead {
            found = self.read_rows(i64::MIN, &seen.window).await?;
        }
        let now = Timestamp::now().0;
        let kept =
            Some(seen.since).filter(|&since| since <= now.saturating_add(SEEN_WINDOW_MILLIS));
        let since = kept.max(found.newest).unwrap_or(0);
        let mut window = seen.window;
        window.extend(found.queued);
        window.retain(|_, at| *at >= since.saturating_sub(SEEN_WINDOW_MILLIS));
        let clock = if set_back { now } else { seen.clock.max(now) };
        let seen = SeenRows {
            since,
            clock,
            window,
        };
        self.db
            .owe_attestations(self.repo, self.remote, &[], None, Some(&seen))?;
        Ok(())
    }

    /// Takes `owed` off the list.
    fn settle(&self, owed: &[OwedAttestation]) -> Result<(), DbError> {
        self.db.settle_attestations(self.repo, self.remote, owed)
    }

    fn refuse(&self, owed: &OwedAttestation, why: &str) -> Result<(), DbError> {
        tracing::warn!(
            store_remote = %self.remote,
            attestation = %owed.id,
            why = %why,
            "an attestation is left out of the store push"
        );
        self.report(|report| {
            report.refused.push(RefusedAttestation {
                id: owed.id.clone(),
                why: why.to_owned(),
            });
        });
        self.settle(std::slice::from_ref(owed))
    }

    /// Leaves `batch` owed: the store refused its call.
    fn hold_back(&self, batch: &[Entry], error: &SyncError) {
        let why = ErrorChain(error).to_string();
        tracing::warn!(
            store_remote = %self.remote,
            attestations = batch.len(),
            why = %why,
            "the store refused a call of attestations; they stay owed"
        );
        self.report(|report| {
            let refused = batch.iter().map(|entry| RefusedAttestation {
                id: entry.owed.id.clone(),
                why: why.clone(),
            });
            report.held_back.extend(refused);
        });
    }

    /// Sends everything owed, a chunk at a time, in one order: what is held back is passed
    /// over until the next pass.
    pub(super) async fn send(&self, repository: &Repository) -> Result<(), AttestError> {
        let mut last = None;
        loop {
            let owed = self
                .db
                .owed_attestations(self.repo, self.remote, last.as_ref(), CHUNK)?;
            let Some(end) = owed.last() else {
                return Ok(());
            };
            last = Some(end.clone());
            let entries = self.load(owed).await?;
            let rows: Vec<NewAttestation> = entries.iter().map(|entry| entry.row.clone()).collect();
            let plan = repository.attestation_batches(&rows);
            let mut entries: Vec<Option<Entry>> = entries.into_iter().map(Some).collect();
            for row in plan.too_large {
                if let Some(entry) = entries[row].take() {
                    let limit = plan.max_bytes;
                    let why = format!("it is over the store's limit of {limit} bytes a call");
                    self.refuse(&entry.owed, &why)?;
                }
            }
            for batch in plan.batches {
                // Nothing goes on for a remote or a repository removed meanwhile.
                self.present()?;
                let batch = batch
                    .into_iter()
                    .filter_map(|row| entries[row].take())
                    .collect();
                self.put(repository, batch).await?;
            }
        }
    }

    /// Sends one batch. The call is all or nothing, so what is refused is dropped, or sent
    /// again without the part refused.
    async fn put(&self, repository: &Repository, batch: Vec<Entry>) -> Result<(), AttestError> {
        let mut batches = vec![batch];
        while let Some(mut batch) = batches.pop() {
            let mut listed = false;
            // Those the store has no room to link go on their own, with no change id.
            let mut unlinked = Vec::new();
            while !batch.is_empty() {
                let rows: Vec<NewAttestation> =
                    batch.iter().map(|entry| entry.row.clone()).collect();
                let answer = within(CALL_BUDGET, repository.put_attestations(&rows)).await?;
                let (at, code, witness, why) = match answer {
                    Ok(_) => break,
                    Err(SyncError::AttestationRefused {
                        row,
                        code,
                        witness,
                        why,
                    }) if row < batch.len() => (row, code, witness, why),
                    Err(error) if about_request(&error) => {
                        self.hold_back(&batch, &error);
                        batch.clear();
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                let row = &batch[at].row;
                if code == "certificate_held" && !row.attestation.certificate.is_empty() {
                    if !listed {
                        listed = true;
                        match self.drop_held_certificates(repository, &mut batch).await {
                            Ok(()) => {}
                            Err(AttestError::Store(error)) if about_request(&error) => {
                                self.hold_back(&batch, &error);
                                batch.clear();
                                continue;
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    // Another writer's put can land between the listing and this one.
                    if !batch[at].row.attestation.certificate.is_empty() {
                        drop_certificate(&mut batch[at], Part::HeldCertificate { trusted: false });
                    }
                } else if code == "witnesses" && !row.attestation.witnesses.is_empty() {
                    // Ours come first, so the ones that fit stay: those from the refused one
                    // on go.
                    let entry = &mut batch[at];
                    let witnesses = &mut entry.row.attestation.witnesses;
                    let fit = witness.unwrap_or(0).min(witnesses.len() - 1);
                    let count = witnesses.len() - fit;
                    witnesses.truncate(fit);
                    entry.omitted.push(Part::Witnesses { count });
                } else if code == "change_ids" && !row.change_ids.is_empty() {
                    let mut entry = batch.remove(at);
                    let count = entry.row.change_ids.len();
                    entry.row.change_ids.clear();
                    entry.omitted.push(Part::ChangeIds { count });
                    unlinked.push(entry);
                } else {
                    let entry = batch.remove(at);
                    self.refuse(&entry.owed, &format!("{code}: {why}"))?;
                }
            }
            self.sent(batch)?;
            if !unlinked.is_empty() {
                batches.push(unlinked);
            }
        }
        Ok(())
    }

    /// Reports the entries the store took and settles them.
    fn sent(&self, batch: Vec<Entry>) -> Result<(), DbError> {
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
            report.omitted.extend(omitted.iter().cloned());
        });
        let settled: Vec<OwedAttestation> = batch
            .into_iter()
            .filter(|entry| !entry.keep)
            .map(|entry| entry.owed)
            .collect();
        self.settle(&settled)
    }

    /// Lists the batch's attestations and takes off each certificate the store holds another
    /// for.
    async fn drop_held_certificates(
        &self,
        repository: &Repository,
        batch: &mut [Entry],
    ) -> Result<(), AttestError> {
        let query = AttestationQuery {
            ids: batch.iter().map(|entry| entry.owed.id.clone()).collect(),
            ..AttestationQuery::default()
        };
        let held = within(CALL_BUDGET, repository.list_attestations(query)).await??;
        let authorities = self.db.authorities()?;
        for stored in held {
            let held = &stored.attestation;
            if held.certificate.is_empty() {
                continue;
            }
            for entry in batch.iter_mut() {
                if entry.owed.id == stored.id && differs(&entry.row.attestation, held) {
                    // Against the key that signed ours, not the one the store listed.
                    let ours = &entry.row.attestation.public_key;
                    let trusted = self.trusts(held, ours, &authorities);
                    drop_certificate(entry, Part::HeldCertificate { trusted });
                }
            }
        }
        Ok(())
    }

    /// Whether the certificate of `held`, which the store took from some writer, is from an
    /// issuer this daemon trusts and binds `signer`, the key of the envelope sent.
    fn trusts(&self, held: &v1::Attestation, signer: &[u8], authorities: &[AuthorityRow]) -> bool {
        if held.issuer_public_key.is_empty() {
            return self.sigstore.as_deref().is_some_and(|root| {
                check_sigstore_bundle(&held.certificate, root)
                    .is_ok_and(|certified| certified.public_key.spki() == signer)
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
            .is_ok_and(|certified| certified.binding.public_key.spki() == signer)
    }

    /// The owed rows as they are sent. One that is gone is settled, and one that cannot be sent
    /// is refused here.
    async fn load(&self, owed: Vec<OwedAttestation>) -> Result<Vec<Entry>, AttestError> {
        let mut rows = Vec::new();
        let mut links = Vec::new();
        for one in owed {
            if let Some(row) = self.db.signed_row(self.repo, one.kind, &one.id)? {
                links.push(match one.kind {
                    AttestationKind::Evidence => self.db.evidence_changes(self.repo, &one.id)?,
                    AttestationKind::Provenance => Vec::new(),
                });
                rows.push((one, row));
                continue;
            }
            tracing::info!(
                attestation = %one.id,
                "an attestation was removed here before it was sent"
            );
            self.settle(std::slice::from_ref(&one))?;
        }
        // Only the links whose commits the remote was given are named to it.
        let commits: BTreeSet<ObjectId> = links
            .iter()
            .flatten()
            .filter_map(|link: &EvidenceChange| object_id(&link.commit_id))
            .collect();
        let given = self.given(commits.into_iter().collect()).await?;
        for links in &mut links {
            links.retain(|link| {
                object_id(&link.commit_id).is_some_and(|commit| given.contains(&commit))
            });
        }
        let keys: BTreeSet<&str> = rows.iter().map(|(_, row)| row.key_id.as_str()).collect();
        let signers = self.signers(&keys.into_iter().collect::<Vec<_>>())?;
        let authorities = self.db.authorities()?;

        let mut entries = Vec::new();
        for ((one, row), links) in rows.into_iter().zip(links) {
            let Some(public_key) = row.public_key else {
                self.refuse(&one, "its signing key is not recorded here")?;
                continue;
            };
            let signer = signers.get(&row.key_id);
            let human = signer.is_some_and(|signer| signer.human);
            let Some(change_ids) = change_ids_of(&one, &row.envelope, &public_key, &links, human)
            else {
                self.refuse(&one, "its stored envelope does not verify")?;
                continue;
            };
            let mut omitted = Vec::new();
            let certificate = signer.map(|signer| signer.certificate.clone());
            let (certificate, issuer_public_key) = match certificate {
                Some(Some(certificate)) => certificate,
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
            let mut change_ids: Vec<String> = change_ids
                .into_iter()
                .filter(|id| is_change_id(id))
                .collect();
            if change_ids.len() > MAX_CHANGE_IDS {
                let count = change_ids.len() - MAX_CHANGE_IDS;
                change_ids.truncate(MAX_CHANGE_IDS);
                omitted.push(Part::ChangeIds { count });
            }
            entries.push(Entry {
                owed: one,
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
                keep: signer.is_some_and(|signer| signer.keyless_off),
            });
        }
        Ok(entries)
    }

    /// Those of `keys` that have a session key.
    fn signers(&self, keys: &[&str]) -> Result<HashMap<String, Signer>, DbError> {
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
                // A person's by the certificate, or by the daemon's own record of the key:
                // either keeps its pass to one change.
                let human = read.row.actor == Actor::Human.as_str()
                    || read
                        .binding
                        .as_ref()
                        .is_some_and(|binding| binding.actor == Actor::Human);
                let signer = Signer {
                    keyless_off: self.sigstore.is_none()
                        && read.row.issuer_kind == IssuerKind::Sigstore.as_str(),
                    certificate: issuer.map(|issuer| (read.row.certificate, issuer)),
                    human,
                };
                (read.row.key_id, signer)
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
