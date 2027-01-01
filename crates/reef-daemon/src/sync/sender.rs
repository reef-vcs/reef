//! Who sends what a store remote is owed (R4.03): one task a remote, started by a push when none
//! runs. A push saves what it owes, asks for a pass and waits a moment for it, so that an
//! ordinary push still says that everything went, and no push waits on a long list or a silent
//! store.
//!
//! A pass reads the rows added since the last one and sends everything owed. The task ends when
//! nothing was asked of it during its last pass, or when the store stops answering, and what is
//! owed stays for the next push to start it again. A request is counted and the end is decided
//! under one lock, so no row saved before a request is left without a sender.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use reef_error::ErrorChain;
use reef_evidence::sigstore::TrustedRoot;
use reef_sync::{Credential, Repository, Store};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::attest::{AttestError, CALL_BUDGET, Report, SentAttestations, Step, within};
use super::push::Positions;
use crate::db::Db;
use crate::model::RepoId;
use crate::repo::RepoHandle;

/// How long a push waits for the pass it asked for.
const PUSH_WAIT: Duration = Duration::from_secs(2);

/// What the task of one remote works with, as the last push gave it.
#[derive(Clone)]
pub(super) struct Context {
    pub(super) db: Arc<Db>,
    pub(super) repo: RepoId,
    pub(super) remote: String,
    pub(super) handle: RepoHandle,
    /// The root Sigstore bundles are checked against; `None` when keyless keys are off.
    pub(super) sigstore: Option<Arc<TrustedRoot>>,
    pub(super) credential: Credential,
    pub(super) shutdown: CancellationToken,
}

/// One push waiting for a pass.
struct Waiter {
    /// The request it made.
    request: u64,
    report: Arc<Mutex<SentAttestations>>,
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
    report: Arc<Mutex<SentAttestations>>,
    done: oneshot::Receiver<()>,
}

impl Ticket {
    /// What the pass did, if it ends within [`PUSH_WAIT`]; else what it has done so far, with
    /// `sending` set. It returns at once when the daemon shuts down.
    pub(super) async fn wait(self) -> SentAttestations {
        let done = tokio::select! {
            done = tokio::time::timeout(PUSH_WAIT, self.done) => matches!(done, Ok(Ok(()))),
            () = self.context.shutdown.cancelled() => false,
        };
        let mut report = lock(&self.report).clone();
        report.sending = !done;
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
        let report: Arc<Mutex<SentAttestations>> = Arc::default();
        let (done, waiting) = oneshot::channel();
        let mut state = lock(&sender.state);
        state.requests += 1;
        let request = state.requests;
        state.context = Some(context.clone());
        state.waiters.push(Waiter {
            request,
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
                    lock(&report).problem = Some(format!("cannot start the sender: {error}"));
                    state.waiters.clear();
                }
            }
        }
        drop(state);
        Ticket {
            context,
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

/// Marks the task ended however it ends, so that the next push starts another.
struct Ended<'a>(&'a Sender);

impl Drop for Ended<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let mut state = lock(&self.0.state);
            state.running = false;
            state.waiters.clear();
        }
    }
}

fn run(sender: &Sender) {
    let _ended = Ended(sender);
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
        Ok(runtime) => runtime.block_on(async {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => {}
                () = passes(sender) => {}
            }
        }),
        Err(error) => {
            let mut state = lock(&sender.state);
            tracing::warn!(%error, "cannot run the sender of attestations");
            state.running = false;
            state.waiters.clear();
        }
    }
}

/// One pass after another, while passes are asked for.
async fn passes(sender: &Sender) {
    // Kept from pass to pass, with what it was made for.
    let mut connection: Option<(Credential, String, Repository)> = None;
    loop {
        let (request, context) = {
            let state = lock(&sender.state);
            (state.requests, state.context.clone())
        };
        let Some(context) = context else { break };
        // What a pass does is told to every push waiting when it is done.
        let report = |change: &dyn Fn(&mut SentAttestations)| {
            for waiter in &lock(&sender.state).waiters {
                change(&mut lock(&waiter.report));
            }
        };
        let outcome = pass(&context, &report, &mut connection).await;
        let problem = outcome.as_ref().err().map(|error| {
            tracing::warn!(
                store_remote = %context.remote,
                error = %ErrorChain(error),
                "not every attestation was sent; what is owed waits for the next push"
            );
            ErrorChain(error).to_string()
        });

        let mut state = lock(&sender.state);
        let ends = outcome.is_err() || state.requests == request;
        // A push that asked while this pass ran is answered by the next, unless none follows.
        let (done, waiting) = std::mem::take(&mut state.waiters)
            .into_iter()
            .partition::<Vec<_>, _>(|waiter| ends || waiter.request <= request);
        state.waiters = waiting;
        for waiter in done {
            if let Some(problem) = &problem {
                lock(&waiter.report)
                    .problem
                    .get_or_insert_with(|| problem.clone());
            }
            // The push may have stopped waiting.
            let _ = waiter.done.send(());
        }
        if ends {
            state.running = false;
            break;
        }
    }
}

/// Reads the rows added since the last pass and sends everything owed. An error ends the task.
async fn pass(
    context: &Context,
    report: &Report<'_>,
    connection: &mut Option<(Credential, String, Repository)>,
) -> Result<(), AttestError> {
    let step = Step {
        db: &context.db,
        repo: context.repo,
        remote: &context.remote,
        handle: &context.handle,
        sigstore: context.sigstore.clone(),
        report,
    };
    let row = step.present()?;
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
        return Ok(());
    }
    // The token goes only to the URL and pin the remote was made for (B14).
    if row.endpoint.as_ref() != Some(&context.credential.remote) {
        return Err(AttestError::Stopped);
    }
    let made_for = (context.credential.clone(), row.store_repository_id);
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
            let repository = within(CALL_BUDGET, async {
                Store::connect(&made_for.0.remote, &made_for.0)
                    .await?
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
