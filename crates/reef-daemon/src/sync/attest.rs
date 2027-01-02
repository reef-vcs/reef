//! The attestations of a store push (R4.03, ADR 0127 decision 11): the evidence and provenance
//! about what the daemon's pushes gave its remote, each with its certificate and witnesses.
//!
//! The ref has moved when this runs, so nothing here fails the push: what cannot be sent is
//! reported, and what is not yet sent stays owed to the remote. A push saves what it owes
//! ([`Step::owe`]) and the remote's task sends it (`sender`).
//!
//! What a store was given is what this daemon pushed to it itself, as the store acknowledged:
//! the tips, and all they reach. Refs, bookmarks and the view play no part: they name a remote
//! and not the store behind it, another daemon on the repository moves them, and they forget
//! what an amend or a landing replaced. A new remote row, and a rolled back or restored store,
//! start with none; a restored state directory keeps them, since older ones only owe more.
//! The tips are saved with what they owe, in one transaction and before the view records the
//! push, so a push cut anywhere finds the same commits again.
//!
//! One rule says what goes, for a row found by either way ([`Step::due`]): evidence goes only
//! when the store was given a commit with the evidence's tree. A provenance record goes with
//! the commit it names.
//!
//! A row added after its commit was given is found by its time ([`SeenRows`]): a link's, a
//! job's acceptance, a record's. Evidence that names only a tree goes with a commit that has
//! the tree. A clock set back by more than the window is noticed by a pass made while it is
//! that far behind the highest reading of an earlier one; set back and passed again between
//! two passes, it can hide a row.
//!
//! No mark is read or written, and no store is asked what it holds.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures::FutureExt as _;
use reef_api::store::v1;
use reef_error::ErrorChain;
use reef_evidence::session::{Actor, IssuerKind, check_certificate};
use reef_evidence::sigstore::{TrustedRoot, check_sigstore_bundle};
use reef_evidence::witness::check_witness;
use reef_evidence::{KeyId, Outcome, Verified, provenance, sha256_hex};
use reef_lib::jj::push::PushError as IndexError;
use reef_lib::jj::remote_view::{GivenCommit, commits_of_change, give, given_of};
use reef_lib::jj::{OpenError, ReadonlyRepo};
use reef_objects::ObjectId;
use reef_sync::{
    AttestationQuery, MAX_CHANGE_IDS, MAX_WITNESSES, NewAttestation, Repository, SyncError,
};
use tonic::Code;

use crate::db::{
    AttestationKind, AuthorityRow, CommitSource, Db, DbError, EvidenceChange, NamedCommit,
    OwedAttestation, Owing, SeenRows, StoreRemoteRow, TipsUpdate, object_id,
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
/// How long the sender gives one call to the store, its retries included. Nobody waits for the
/// sender, and a call carries up to 3 MiB.
pub(super) const CALL_BUDGET: Duration = Duration::from_mins(1);
/// The most rows one call carries.
const CALL_ROWS: usize = 50;

/// What the task of a remote keeps from one pass to the next.
pub(super) struct Health {
    /// Why the last call or pass failed, until the store answers about rows again.
    pub(super) failure: Option<String>,
    /// What a pass refused, left out or could not read with no push left waiting to hear it:
    /// the next push is told, once.
    untold: SentAttestations,
    /// The remote's row `untold` was collected for.
    untold_for: Option<StoreRemoteRow>,
    /// How many rows in a row ran out of time alone, in one pass.
    slow_rows: u8,
    /// The most rows the next call carries: halved when one runs out of time, doubled again
    /// when one goes.
    rows: usize,
}

impl Default for Health {
    fn default() -> Health {
        Health {
            failure: None,
            untold: SentAttestations::default(),
            untold_for: None,
            slow_rows: 0,
            rows: CALL_ROWS,
        }
    }
}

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
    #[error("the store did not answer in time")]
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

fn is_change_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// What names `row` of `table` in [`SeenRows::window`].
fn window_key(table: &str, row: &NamedCommit) -> String {
    format!("{table}:{}:{}", row.id, row.row)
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

impl Health {
    pub(super) fn start_pass(&mut self) {
        self.slow_rows = 0;
    }

    /// Keeps what no push to `row`'s store waited to hear.
    pub(super) fn keep(&mut self, row: &StoreRemoteRow, report: SentAttestations) {
        if !self
            .untold_for
            .as_ref()
            .is_some_and(|of| of.stands_for(row))
        {
            self.untold = SentAttestations::default();
            self.untold_for = Some(row.clone());
        }
        self.untold.refused.extend(report.refused);
        self.untold.omitted.extend(report.omitted);
        if self.untold.problem.is_none() {
            self.untold.problem = report.problem;
        }
    }

    /// What was kept, once, for a push to `row`'s store; what was kept for another is dropped.
    pub(super) fn take_untold(&mut self, row: &StoreRemoteRow) -> SentAttestations {
        let untold = std::mem::take(&mut self.untold);
        match self.untold_for.take() {
            Some(of) if of.stands_for(row) => untold,
            _ => SentAttestations::default(),
        }
    }
}

/// The attestations of one store remote.
pub(super) struct Step<'a> {
    pub(super) db: &'a Arc<Db>,
    pub(super) repo: RepoId,
    pub(super) remote: &'a str,
    /// The remote's row as it was when this step was made: what is sent to its store is
    /// never written under another's.
    pub(super) row: &'a StoreRemoteRow,
    pub(super) handle: &'a RepoHandle,
    pub(super) health: &'a Mutex<Health>,
    /// How long one call gets.
    pub(super) budget: Duration,
    /// The root Sigstore bundles are checked against; `None` when keyless keys are off.
    pub(super) sigstore: Option<Arc<TrustedRoot>>,
    pub(super) report: &'a Report<'a>,
}

/// The change ids to send `owed` with: `None` when its stored envelope does not verify, or is
/// not the one its id names. `not_a_persons` says the daemon knows the signing key, and not
/// as a person's.
fn change_ids_of(
    owed: &OwedAttestation,
    envelope: &[u8],
    public_key: &[u8],
    not_a_persons: bool,
) -> Option<BTreeSet<String>> {
    let (canonical, change_ids) = match owed.kind {
        AttestationKind::Evidence => {
            let verified = Verified::check(envelope, public_key).ok()?;
            // A person's pass is about the diff they read, so only the change the add that
            // stored it named goes with it (ADR 0112). So too when the key may be one.
            let every_link = verified.index.result != Outcome::Pass || not_a_persons;
            let change_ids = owed
                .links
                .iter()
                .filter(|&(_, &first_add)| first_add || every_link)
                .map(|(change_id, _)| change_id.clone())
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

/// A piece of evidence and what names commits for it.
struct Named {
    id: String,
    tree: Option<ObjectId>,
    links: Vec<EvidenceChange>,
    /// The commit and change of each job that gave it.
    jobs: Vec<(String, String)>,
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

    fn health(&self) -> MutexGuard<'_, Health> {
        self.health.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Fails once the remote's row is not the one this step was made with: removed, stopped,
    /// or for another store.
    pub(super) fn present(&self) -> Result<(), AttestError> {
        self.db
            .store_remote(self.repo, self.remote)?
            .filter(|row| row.stands_for(self.row))
            .map(drop)
            .ok_or(AttestError::Stopped)
    }

    /// The repository as loaded now. Its own thread only loads it: what reads it runs on the
    /// caller's, so that a walk of a long history holds nothing else up.
    ///
    /// A collection may run meanwhile. The index was read when the repository was loaded, and
    /// each commit is read from the object store, so one that has gone is an error and never a
    /// shorter answer. Reads that must agree use one load.
    async fn loaded(&self) -> Result<Arc<ReadonlyRepo>, AttestError> {
        self.handle
            .call_async(|head| {
                async move { head.refresh().await.map_err(AttestError::Load) }.boxed_local()
            })
            .await?
    }

    /// Saves as owed the provenance and evidence a push of `new` adds to what the remote was
    /// given, and the tips. It runs before the view records the push. Nothing of a commit's
    /// files is read: they may not be on this machine.
    pub(super) async fn owe(&self, new: ObjectId) -> Result<(), AttestError> {
        let saved = self.db.attestation_tips(self.repo, self.remote)?;
        let repo = self.loaded().await?;
        let given = give(&repo, new, &saved).await.map_err(AttestError::Index)?;
        let mut evidence = BTreeSet::new();
        let mut records = BTreeSet::new();
        for commit in &given.commits {
            let tree = commit.tree.map(|tree| tree.hex());
            let (about_tree, record) =
                self.db
                    .attestation_ids_of(self.repo, &commit.id.hex(), tree.as_deref())?;
            evidence.extend(about_tree);
            records.extend(record);
        }
        let tips: Vec<ObjectId> = given.tips.iter().map(|tip| tip.commit).collect();
        let mut owing = self.due(&repo, evidence, &given.commits, &tips).await?;
        owing.extend(records.into_iter().map(record_owing));
        let update = TipsUpdate {
            from_saved: !saved.is_empty(),
            remove: saved
                .iter()
                .map(|tip| tip.commit)
                .filter(|&commit| given.tips.iter().all(|tip| tip.commit != commit))
                .collect(),
            add: given
                .tips
                .into_iter()
                .filter(|tip| !saved.contains(tip))
                .collect(),
        };
        self.db.owe_attestations(
            self.repo,
            self.remote,
            self.row,
            &owing,
            Some(&update),
            None,
        )?;
        Ok(())
    }

    /// **Evidence goes to a store only when the store was given a commit with the evidence's
    /// tree.** This is the one place that says so, for a row found by the commits a push adds
    /// and for one found by its time. Of `ids`, those due, each with the links that count.
    /// `added` are the commits a push is giving the store, and `tips` reach all it was given.
    ///
    /// A link counts when the store was given a commit of the link's change with that tree
    /// (ADR 0055 decision 5: a describe or a tree-keeping rebase keeps the evidence), and a
    /// job's acceptance makes evidence due by the same rule, though it links nothing. A link
    /// to a given commit with another tree neither counts nor makes anything due: it would
    /// tell the store about work it never got. Decided now and saved, since the change can
    /// be amended before the row goes.
    async fn due(
        &self,
        repo: &ReadonlyRepo,
        ids: BTreeSet<String>,
        added: &[GivenCommit],
        tips: &[ObjectId],
    ) -> Result<Vec<Owing>, AttestError> {
        let mut evidence = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(tree) = self.db.evidence_tree(self.repo, &id)? else {
                continue;
            };
            evidence.push(Named {
                tree: object_id(&tree),
                links: self.db.evidence_changes(self.repo, &id)?,
                jobs: self.db.evidence_job_commits(self.repo, &id)?,
                id,
            });
        }
        if evidence.is_empty() {
            return Ok(Vec::new());
        }
        let added: HashSet<ObjectId> = added.iter().filter_map(|commit| commit.tree).collect();
        let mut changes: HashMap<String, Vec<ObjectId>> = HashMap::new();
        for change_id in evidence.iter().flat_map(|one| {
            let linked = one.links.iter().map(|link| &link.change_id);
            linked.chain(one.jobs.iter().map(|(_, change_id)| change_id))
        }) {
            if !changes.contains_key(change_id) {
                let commits = commits_of_change(repo, change_id)
                    .await
                    .map_err(AttestError::Index)?;
                changes.insert(change_id.clone(), commits);
            }
        }
        let named: BTreeSet<ObjectId> = evidence
            .iter()
            .flat_map(|one| {
                let linked = one.links.iter().map(|link| &link.commit_id);
                let tested = one.jobs.iter().map(|(commit_id, _)| commit_id);
                linked.chain(tested).filter_map(|id| object_id(id))
            })
            .chain(changes.values().flatten().copied())
            .collect();
        let named: Vec<ObjectId> = named.into_iter().collect();
        let given: HashMap<ObjectId, Option<ObjectId>> = given_of(repo, tips, &named)
            .await
            .map_err(AttestError::Index)?
            .into_iter()
            .map(|commit| (commit.id, commit.tree))
            .collect();
        let due = evidence.into_iter().filter_map(|one| {
            let tree = one.tree?;
            let has_it = |commit: &ObjectId| given.get(commit) == Some(&Some(tree));
            // The commit a link or a job names, or another commit of its change.
            let given_with_it = |commit_id: &str, change_id: &str| {
                object_id(commit_id).is_some_and(|id| has_it(&id))
                    || changes[change_id].iter().any(has_it)
            };
            let links: BTreeMap<String, bool> = one
                .links
                .iter()
                .filter(|link| given_with_it(&link.commit_id, &link.change_id))
                .map(|link| (link.change_id.clone(), link.first_add))
                .collect();
            let due = added.contains(&tree)
                || !links.is_empty()
                || one
                    .jobs
                    .iter()
                    .any(|(commit_id, change_id)| given_with_it(commit_id, change_id));
            due.then_some(Owing {
                kind: AttestationKind::Evidence,
                id: one.id,
                links,
            })
        });
        Ok(due.collect())
    }

    /// Those of `page` that may be due: the commit a row names was given, or for a link or a
    /// job's acceptance, another commit of its change was.
    async fn may_be_due(
        repo: &ReadonlyRepo,
        mut page: Vec<NamedCommit>,
        tips: &[ObjectId],
    ) -> Result<Vec<NamedCommit>, AttestError> {
        if page.is_empty() {
            return Ok(page);
        }
        let mut changes: HashMap<String, Vec<ObjectId>> = HashMap::new();
        for row in page.iter().filter(|row| !row.change_id.is_empty()) {
            if !changes.contains_key(&row.change_id) {
                let commits = commits_of_change(repo, &row.change_id)
                    .await
                    .map_err(AttestError::Index)?;
                changes.insert(row.change_id.clone(), commits);
            }
        }
        let named: BTreeSet<ObjectId> = page
            .iter()
            .filter_map(|row| object_id(&row.commit_id))
            .chain(changes.values().flatten().copied())
            .collect();
        let named: Vec<ObjectId> = named.into_iter().collect();
        let given: HashSet<ObjectId> = given_of(repo, tips, &named)
            .await
            .map_err(AttestError::Index)?
            .into_iter()
            .map(|commit| commit.id)
            .collect();
        page.retain(|row| {
            object_id(&row.commit_id).is_some_and(|commit| given.contains(&commit))
                || changes
                    .get(&row.change_id)
                    .is_some_and(|commits| commits.iter().any(|c| given.contains(c)))
        });
        Ok(page)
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
                    change_id: String::new(),
                    at: row.at,
                });
                let full = page.len() == PAGE;
                page.retain(|row| !window.contains_key(&window_key(table, row)));
                let tips = self.db.attestation_tips(self.repo, self.remote)?;
                let tips: Vec<ObjectId> = tips.iter().map(|tip| tip.commit).collect();
                // One load for both: a collection between two would drop what the first kept.
                let repo = self.loaded().await?;
                let mut page = Self::may_be_due(&repo, page, &tips).await?;
                let ids: BTreeSet<String> = page.iter().map(|row| row.id.clone()).collect();
                let owing = match kind {
                    AttestationKind::Evidence => self.due(&repo, ids, &[], &tips).await?,
                    AttestationKind::Provenance => ids.into_iter().map(record_owing).collect(),
                };
                let due: HashSet<&str> = owing.iter().map(|one| one.id.as_str()).collect();
                page.retain(|row| due.contains(row.id.as_str()));
                found.ahead |= page
                    .iter()
                    .any(|row| row.at > now.saturating_add(SEEN_WINDOW_MILLIS));
                for row in &page {
                    found.queued.insert(window_key(table, row), row.at);
                }
                self.db
                    .owe_attestations(self.repo, self.remote, self.row, &owing, None, None)?;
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
        // A row written while this read runs can be behind it: the next read starts no later
        // than here.
        let started = Timestamp::now().0;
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
        let since = kept.max(found.newest).unwrap_or(0).min(started);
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
            .owe_attestations(self.repo, self.remote, self.row, &[], None, Some(&seen))?;
        Ok(())
    }

    /// Takes `owed` off the list.
    fn settle(&self, owed: &[OwedAttestation]) -> Result<(), DbError> {
        self.db
            .settle_attestations(self.repo, self.remote, self.row, owed)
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

    /// Leaves `batch` owed: its call did not go through, for a reason about it alone.
    fn hold_back(&self, batch: &[Entry], why: &str) {
        tracing::warn!(
            store_remote = %self.remote,
            attestations = batch.len(),
            why = %why,
            "a call of attestations did not go through; they stay owed"
        );
        self.report(|report| {
            let refused = batch.iter().map(|entry| RefusedAttestation {
                id: entry.owed.id.clone(),
                why: why.to_owned(),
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
            let entries = self.load(owed)?;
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
                let mut rest: Vec<Entry> = batch
                    .into_iter()
                    .filter_map(|row| entries[row].take())
                    .collect();
                while !rest.is_empty() {
                    // Nothing goes on for a remote removed or replaced meanwhile.
                    self.present()?;
                    let take = self.health().rows.min(rest.len());
                    let later = rest.split_off(take);
                    let batch = std::mem::replace(&mut rest, later);
                    self.put(repository, batch).await?;
                }
            }
        }
    }

    /// A call of `batch` got no answer in time: its halves go on `batches`, or for one row,
    /// that row is held back. `false` when the second row in a row ran out alone, which says
    /// it is the store.
    fn ran_out(&self, batch: &mut Vec<Entry>, batches: &mut Vec<Vec<Entry>>, why: &str) -> bool {
        let half = (batch.len() / 2).max(1);
        let mut health = self.health();
        health.rows = half;
        health.failure = Some(why.to_owned());
        if batch.len() > 1 {
            batches.push(batch.split_off(half));
            batches.push(std::mem::take(batch));
            return true;
        }
        health.slow_rows += 1;
        if health.slow_rows < 2 {
            drop(health);
            self.hold_back(batch, why);
            batch.clear();
            return true;
        }
        health.slow_rows = 0;
        false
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
                let answer = within(self.budget, repository.put_attestations(&rows)).await;
                let ran_out = match &answer {
                    Ok(Err(error @ SyncError::Unavailable(refusal))) => (refusal.code
                        == Code::DeadlineExceeded)
                        .then(|| ErrorChain(error).to_string()),
                    Ok(_) => None,
                    Err(silent) => Some(ErrorChain(silent).to_string()),
                };
                if let Some(why) = ran_out
                    && self.ran_out(&mut batch, &mut batches, &why)
                {
                    continue;
                }
                let answer = answer?;
                let about_rows = match &answer {
                    Ok(_) | Err(SyncError::AttestationRefused { .. }) => true,
                    Err(error) => about_request(error),
                };
                if about_rows {
                    self.health().failure = None;
                }
                let (at, code, witness, why) = match answer {
                    Ok(_) => {
                        let mut health = self.health();
                        health.slow_rows = 0;
                        health.rows = (health.rows * 2).min(CALL_ROWS);
                        break;
                    }
                    Err(SyncError::AttestationRefused {
                        row,
                        code,
                        witness,
                        why,
                    }) if row < batch.len() => (row, code, witness, why),
                    Err(error) if about_request(&error) => {
                        self.hold_back(&batch, &ErrorChain(&error).to_string());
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
                                self.hold_back(&batch, &ErrorChain(&error).to_string());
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
        let held = within(self.budget, repository.list_attestations(query)).await??;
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
    fn load(&self, owed: Vec<OwedAttestation>) -> Result<Vec<Entry>, AttestError> {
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
            self.settle(std::slice::from_ref(&one))?;
        }
        let keys: BTreeSet<&str> = rows.iter().map(|(_, row)| row.key_id.as_str()).collect();
        let signers = self.signers(&keys.into_iter().collect::<Vec<_>>())?;
        let authorities = self.db.authorities()?;

        let mut entries = Vec::new();
        for (one, row) in rows {
            let Some(public_key) = row.public_key else {
                self.refuse(&one, "its signing key is not recorded here")?;
                continue;
            };
            let signer = signers.get(&row.key_id);
            let not_a_persons = signer.is_some_and(|signer| !signer.human);
            let Some(change_ids) = change_ids_of(&one, &row.envelope, &public_key, not_a_persons)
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

fn record_owing(id: String) -> Owing {
    Owing {
        kind: AttestationKind::Provenance,
        id,
        links: BTreeMap::new(),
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
