//! Who sends what a store remote is owed (R4.03): one task a remote, started by a push when none
//! runs. A push saves what it owes, asks for a pass and waits a moment for it, so that an
//! ordinary push still says that everything went, and no push waits on a long list or a silent
//! store.
//!
//! A pass reads the rows added since the last one and sends everything owed. An error ends the
//! pass and what is owed stays. The task ends when nothing was asked of it during its last pass,
//! and the next push starts it again. A request is counted and the end is decided under one
//! lock, so no row saved before a request is left without a sender. Why the last call failed is
//! kept, and every push reports it until a call succeeds.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use reef_error::ErrorChain;
use reef_evidence::sigstore::TrustedRoot;
use reef_sync::{Credential, Repository, Store};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::attest::{AttestError, Health, Report, SentAttestations, Step, within};
use super::push::Positions;
#[cfg(feature = "testing")]
use super::push::{Hook, PushPoint};
use crate::db::{Db, StoreRemoteRow};
use crate::model::RepoId;
use crate::repo::RepoHandle;

/// How long a push waits for the pass it asked for.
pub(super) const PUSH_WAIT: Duration = Duration::from_secs(2);

/// What the task of one remote works with, as the last push gave it.
#[derive(Clone)]
pub(super) struct Context {
    pub(super) db: Arc<Db>,
    pub(super) repo: RepoId,
    pub(super) remote: String,
    pub(super) handle: RepoHandle,
    /// The root Sigstore bundles are checked against; `None` when keyless keys are off.
    pub(super) sigstore: Option<Arc<TrustedRoot>>,
    /// The remote's row the push was made under.
    pub(super) row: StoreRemoteRow,
    pub(super) credential: Credential,
    pub(super) shutdown: CancellationToken,
    /// How long one call to the store gets.
    pub(super) budget: Duration,
    /// How long the push waits for the pass it asked for.
    pub(super) push_wait: Duration,
    #[cfg(feature = "testing")]
    pub(super) hook: Option<Hook>,
}

/// One push waiting for a pass.
struct Waiter {
    /// The request it made.
    request: u64,
    /// The remote's row its push was made under.
    row: StoreRemoteRow,
    /// What the push hears; `None` once it has stopped waiting.
    report: Arc<Mutex<Option<SentAttestations>>>,
    done: oneshot::Sender<()>,
}

#[derive(Default)]
struct State {
    running: bool,
    /// How many passes have been asked for.
    requests: u64,
    context: Option<Context>,
    waiters: Vec<Waiter>,
}

#[derive(Default)]
struct Sender {
    state: Mutex<State>,
    health: Mutex<Health>,
}

/// The senders of one daemon.
#[derive(Default)]
pub(super) struct Senders {
    remotes: Mutex<BTreeMap<(RepoId, String), Arc<Sender>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A push's wait for the pass it asked for.
pub(super) struct Ticket {
    context: Context,
    sender: Arc<Sender>,
    report: Arc<Mutex<Option<SentAttestations>>>,
    done: oneshot::Receiver<()>,
}

impl Drop for Ticket {
    /// A push given up before it waited hears nothing: what it had been told is kept.
    fn drop(&mut self) {
        if let Some(report) = lock(&self.report).take() {
            lock(&self.sender.health).keep(&self.context.row, report);
        }
    }
}

impl Ticket {
    /// What the pass did, if it ends within [`PUSH_WAIT`]; else what it has done so far, with
    /// `sending` set. It returns at once when the daemon shuts down.
    pub(super) async fn wait(mut self) -> SentAttestations {
        // `Some(false)`: the task is gone without having answered, so nothing is sending.
        let answered = tokio::select! {
            done = tokio::time::timeout(self.context.push_wait, &mut self.done) => {
                done.ok().map(|done| done.is_ok())
            }
            () = self.context.shutdown.cancelled() => None,
        };
        // From here on the sender keeps what this push would have heard.
        let mut report = lock(&self.report).take().unwrap_or_default();
        let untold = lock(&self.sender.health).take_untold(&self.context.row);
        report.refused.extend(untold.refused);
        report.omitted.extend(untold.omitted);
        if report.problem.is_none() {
            report.problem = untold.problem;
        }
        report.sending = answered.is_none();
        if answered == Some(false) {
            report.problem.get_or_insert_with(|| {
                "the task that sends attestations ended early; the next push starts it again"
                    .to_owned()
            });
        }
        if let Some(failure) = &lock(&self.sender.health).failure {
            report.problem.get_or_insert_with(|| failure.clone());
        }
        if self.context.shutdown.is_cancelled() {
            report.sending = false;
            report
                .problem
                .get_or_insert_with(|| "the daemon is shutting down".to_owned());
        }
        match self
            .context
            .db
            .count_owed_attestations(self.context.repo, &self.context.remote)
        {
            Ok(owed) => report.owed = owed,
            Err(error) => {
                report.problem.get_or_insert_with(|| error.to_string());
            }
        }
        report
    }
}

impl Senders {
    /// Asks for a pass over what `context.remote` is owed, starting the remote's task when
    /// none runs. It does not wait.
    pub(super) fn request(&self, context: Context) -> Ticket {
        let sender = Arc::clone(
            lock(&self.remotes)
                .entry((context.repo, context.remote.clone()))
                .or_default(),
        );
        let report = Arc::new(Mutex::new(Some(SentAttestations::default())));
        let (done, waiting) = oneshot::channel();
        let mut state = lock(&sender.state);
        state.requests += 1;
        let request = state.requests;
        state.context = Some(context.clone());
        state.waiters.push(Waiter {
            request,
            row: context.row.clone(),
            report: Arc::clone(&report),
            done,
        });
        if !state.running {
            let task = Arc::clone(&sender);
            let spawned = std::thread::Builder::new()
                .name(format!("reef-send-{}", context.repo))
                .spawn(move || run(&task));
            match spawned {
                Ok(_) => state.running = true,
                Err(error) => {
                    if let Some(report) = lock(&report).as_mut() {
                        report.problem = Some(format!("cannot start the sender: {error}"));
                    }
                    state.waiters.clear();
                }
            }
        }
        drop(state);
        Ticket {
            context,
            sender,
            report,
            done: waiting,
        }
    }

    /// Whether the task of `remote` runs.
    #[cfg(feature = "testing")]
    pub(super) fn running(&self, repo: RepoId, remote: &str) -> bool {
        lock(&self.remotes)
            .get(&(repo, remote.to_owned()))
            .is_some_and(|sender| lock(&sender.state).running)
    }
}

/// Ends the task unless it ended in order: on a panic, a runtime that cannot be built, a
/// shutdown or a test's say-so, the pushes waiting are told nothing is sending, and the next
/// push starts another.
struct Ended<'a> {
    sender: &'a Sender,
    in_order: bool,
}

impl Drop for Ended<'_> {
    fn drop(&mut self) {
        if !self.in_order {
            let mut state = lock(&self.sender.state);
            state.running = false;
            state.waiters.clear();
        }
    }
}

fn run(sender: &Sender) {
    let mut ended = Ended {
        sender,
        in_order: false,
    };
    let Some(shutdown) = lock(&sender.state)
        .context
        .as_ref()
        .map(|context| context.shutdown.clone())
    else {
        return;
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    match runtime {
        Ok(runtime) => {
            ended.in_order = runtime.block_on(async {
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => false,
                    in_order = passes(sender) => in_order,
                }
            });
        }
        Err(error) => tracing::warn!(%error, "cannot run the sender of attestations"),
    }
}

/// One pass after another, while passes are asked for.
///
/// An error ends a pass and not the asking: a push that asked meanwhile, with another token
/// perhaps, gets a pass of its own. `true` once the task has ended in order, with no push
/// left waiting.
async fn passes(sender: &Sender) -> bool {
    // Kept from pass to pass, with what it was made for.
    let mut connection: Option<(Credential, String, Repository)> = None;
    loop {
        let (request, context) = {
            let state = lock(&sender.state);
            (state.requests, state.context.clone())
        };
        let Some(context) = context else {
            return false;
        };
        #[cfg(feature = "testing")]
        if context
            .hook
            .as_ref()
            .is_some_and(|hook| hook(PushPoint::Sending))
        {
            return false;
        }
        // What a pass does is told to every push waiting when it is done.
        // With none left to hear it, it is kept for the next push. A push made under another
        // row hears nothing of this one's store.
        let report = |change: &dyn Fn(&mut SentAttestations)| {
            let mut heard = false;
            for waiter in &lock(&sender.state).waiters {
                if waiter.row.stands_for(&context.row)
                    && let Some(report) = lock(&waiter.report).as_mut()
                {
                    change(report);
                    heard = true;
                }
            }
            if !heard {
                let mut unheard = SentAttestations::default();
                change(&mut unheard);
                lock(&sender.health).keep(&context.row, unheard);
            }
        };
        let outcome = pass(&context, &sender.health, &report, &mut connection).await;
        let problem = outcome.as_ref().err().map(|error| {
            tracing::warn!(
                store_remote = %context.remote,
                error = %ErrorChain(error),
                "not every attestation was sent; what is owed waits for the next push"
            );
            ErrorChain(error).to_string()
        });
        // A removed or replaced row says nothing of the store the next push goes to.
        if let (Some(problem), Err(error)) = (&problem, &outcome)
            && !matches!(error, AttestError::Stopped)
        {
            lock(&sender.health).failure = Some(problem.clone());
        }

        let mut state = lock(&sender.state);
        let ends = state.requests == request;
        // A push that asked while this pass ran is answered by the next, unless none follows.
        let (done, waiting) = std::mem::take(&mut state.waiters)
            .into_iter()
            .partition::<Vec<_>, _>(|waiter| ends || waiter.request <= request);
        state.waiters = waiting;
        for waiter in done {
            if waiter.row.stands_for(&context.row)
                && let (Some(problem), Some(report)) = (&problem, lock(&waiter.report).as_mut())
            {
                report.problem.get_or_insert_with(|| problem.clone());
            }
            // The push may have stopped waiting.
            let _ = waiter.done.send(());
        }
        if ends {
            state.running = false;
            return true;
        }
    }
}

/// Reads the rows added since the last pass and sends everything owed.
async fn pass(
    context: &Context,
    health: &Mutex<Health>,
    report: &Report<'_>,
    connection: &mut Option<(Credential, String, Repository)>,
) -> Result<(), AttestError> {
    let row = context
        .db
        .store_remote(context.repo, &context.remote)?
        .filter(|row| row.stands_for(&context.row))
        .ok_or(AttestError::Stopped)?;
    lock(health).start_pass();
    let step = Step {
        db: &context.db,
        repo: context.repo,
        remote: &context.remote,
        row: &row,
        handle: &context.handle,
        health,
        budget: context.budget,
        sigstore: context.sigstore.clone(),
        report,
    };
    // A failure to read new rows keeps nothing else from going.
    if let Err(error) = step.find_new().await {
        tracing::warn!(
            store_remote = %context.remote,
            error = %ErrorChain(&error),
            "cannot look for new evidence and provenance"
        );
        let problem = ErrorChain(&error).to_string();
        report(&|report| {
            report.problem.get_or_insert_with(|| problem.clone());
        });
    }
    if context
        .db
        .count_owed_attestations(context.repo, &context.remote)?
        == 0
    {
        // Nothing is left that a failure was about.
        lock(health).failure = None;
        return Ok(());
    }
    // The token goes only to the URL and pin the remote was made for (B14).
    if row.endpoint.as_ref() != Some(&context.credential.remote) {
        return Err(AttestError::Stopped);
    }
    let made_for = (context.credential.clone(), row.store_repository_id.clone());
    let repository = match connection {
        Some((credential, id, repository))
            if credential.remote == made_for.0.remote
                && credential.token.expose() == made_for.0.token.expose()
                && *id == made_for.1 =>
        {
            repository.clone()
        }
        _ => {
            let positions = Arc::new(Positions {
                db: Arc::clone(&context.db),
                repo: context.repo,
                remote: context.remote.clone(),
            });
            let repository = within(context.budget, async {
                // A call's own retries end in time for it to answer with the store's reason:
                // one attempt takes 35 seconds at most.
                Store::connect(&made_for.0.remote, &made_for.0)
                    .await?
                    .with_retry_budget(context.budget * 5 / 12)
                    .repository(&made_for.1, positions)
                    .await
            })
            .await??;
            *connection = Some((made_for.0, made_for.1, repository.clone()));
            repository
        }
    };
    step.send(&repository).await
}
