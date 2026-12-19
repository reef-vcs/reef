//! Instruction webhooks (R3.46, ADR 0120): telling a runner the operator
//! controls that an instruction waits. One sender task posts a signed
//! message, without the instruction's text, through the outbound guard; the
//! runner claims the instruction by id, and the claim is the one gate
//! (d1). The row in `webhook_deliveries` is the only delivery state, so
//! retries survive restarts.

pub(crate) mod payload;
pub(crate) mod quote;
pub(crate) mod schedule;
pub(crate) mod sign;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
#[cfg(any(test, feature = "testing"))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use rand::RngExt as _;
use tokio::sync::Notify;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::config::WebhookEntry;
use crate::daemon::AppState;
use crate::db::{
    AttemptOutcome, CommentEventRow, CommentRow, Db, EndpointSummary, WebhookDeliveryRow,
};
use crate::model::{RepoId, RepositoryRecord, Timestamp, WorkspaceId, duration_millis};
use crate::outbound::{self, Transport};

/// After attempt n (1-based) fails, the next waits
/// [`RETRY_WAITS`][n - 1], ±10 %.
pub(crate) const RETRY_WAITS: [Duration; 6] = [
    Duration::from_secs(5),
    Duration::from_mins(5),
    Duration::from_mins(30),
    Duration::from_hours(2),
    Duration::from_hours(5),
    Duration::from_hours(10),
];
/// The last attempt is the seventh, about 17 h 35 min after the first.
pub(crate) const MAX_ATTEMPTS: u32 = 7;
/// The most `[[webhooks]]` entries a config may hold.
pub(crate) const MAX_ENDPOINTS: usize = 8;
/// The largest message the daemon builds.
pub(crate) const MAX_PAYLOAD: usize = 16 << 10;
/// The longest `delay` a `[[webhooks]]` entry may name.
pub(crate) const MAX_DELAY: Duration = Duration::from_hours(1);
/// How recent a pending instruction reconcile enqueues.
pub(crate) const RECONCILE_WINDOW: Duration = Duration::from_hours(1);
/// The most pending instructions reconcile enqueues at one start.
const RECONCILE_LIMIT: usize = 500;
/// The most due rows one pass takes.
pub(crate) const DUE_BATCH: usize = 64;
/// How long a quote may take.
pub(crate) const QUOTE_TIMEOUT: Duration = Duration::from_secs(5);

/// What a committed comment event asks of delivery (R3.46, d1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EventAction {
    /// The instruction entered `pending` from creation or confirmation.
    Enqueue,
    /// It left `pending` before a 2xx: skip a waiting delivery with this
    /// reason.
    Skip(String),
    /// Nothing to do for delivery.
    Ignore,
}

/// The delivery action for one committed event.
pub(crate) fn event_action(event: &CommentEventRow) -> EventAction {
    let from = event.from_state.as_deref();
    let to = event.to_state.as_deref();
    match (from, to) {
        (None | Some("awaiting_confirmation"), Some("pending")) => EventAction::Enqueue,
        (Some("pending"), Some("delivered" | "running")) => EventAction::Skip(format!(
            "taken (channel `{}`)",
            event.channel.as_deref().unwrap_or("sdk")
        )),
        (Some("pending"), Some("cancelled")) => {
            EventAction::Skip(format!("cancelled (`{}`)", event.cause))
        }
        _ => EventAction::Ignore,
    }
}

/// One `[[webhooks]]` entry with the URL's address and its repository
/// selectors, canonicalized once at start.
struct Endpoint {
    entry: WebhookEntry,
    address: String,
    repos: Vec<RepoMatch>,
}

/// How a `[[webhooks]]` entry's `repos` names a repository: its 16-hex id
/// or a root path.
enum RepoMatch {
    Id(RepoId),
    Root(PathBuf),
}

/// The daemon's webhook sender: the configured entries, their selection, and
/// the one task that posts due deliveries.
pub(crate) struct Webhooks {
    entries: Vec<Endpoint>,
    canonical_roots: HashMap<RepoId, PathBuf>,
    transport: Mutex<Arc<Transport>>,
    wake: Arc<Notify>,
    shared: Arc<Mutex<Weak<Shared>>>,
    #[cfg(any(test, feature = "testing"))]
    passes: Arc<AtomicU64>,
    #[cfg(any(test, feature = "testing"))]
    in_flight: tokio::sync::RwLock<()>,
}

struct Shared {
    _stop: DropGuard,
}

impl Webhooks {
    /// Builds the sender from `entries`; repository roots are canonicalized
    /// once here.
    pub(crate) fn new(entries: &[WebhookEntry], db: &Db) -> Webhooks {
        let canonical_roots = db
            .repositories()
            .unwrap_or_default()
            .into_iter()
            .map(|repo| {
                let root = std::fs::canonicalize(&repo.root).unwrap_or_else(|_| repo.root.clone());
                (repo.id, root)
            })
            .collect();
        let entries = entries
            .iter()
            .map(|entry| Endpoint {
                address: outbound::webhook_address(&entry.url).unwrap_or_default(),
                repos: entry
                    .repos
                    .iter()
                    .map(|text| match text.parse::<RepoId>() {
                        Ok(id) => RepoMatch::Id(id),
                        Err(_) => RepoMatch::Root(
                            std::fs::canonicalize(text.as_str())
                                .unwrap_or_else(|_| PathBuf::from(text.as_str())),
                        ),
                    })
                    .collect(),
                entry: entry.clone(),
            })
            .collect();
        Webhooks {
            entries,
            canonical_roots,
            transport: Mutex::new(Arc::new(Transport::default())),
            wake: Arc::new(Notify::new()),
            shared: Arc::new(Mutex::new(Weak::new())),
            #[cfg(any(test, feature = "testing"))]
            passes: Arc::new(AtomicU64::new(0)),
            #[cfg(any(test, feature = "testing"))]
            in_flight: tokio::sync::RwLock::new(()),
        }
    }

    /// The first entry in file order whose `repos` accepts `repo` and whose
    /// `harnesses` accepts `harness`. A non-empty `harnesses` never matches
    /// an instruction whose target declared none.
    pub(crate) fn select(
        &self,
        repo: &RepositoryRecord,
        harness: Option<&str>,
    ) -> Option<&WebhookEntry> {
        let canonical = self
            .canonical_roots
            .get(&repo.id)
            .cloned()
            .or_else(|| std::fs::canonicalize(&repo.root).ok())
            .unwrap_or_else(|| repo.root.clone());
        for endpoint in &self.entries {
            let repo_matches = endpoint.repos.is_empty()
                || endpoint.repos.iter().any(|selector| match selector {
                    RepoMatch::Id(id) => *id == repo.id,
                    RepoMatch::Root(root) => root == &canonical,
                });
            if !repo_matches {
                continue;
            }
            let harness_matches = endpoint.entry.harnesses.is_empty()
                || harness.is_some_and(|harness| {
                    !harness.is_empty() && endpoint.entry.harnesses.iter().any(|h| h == harness)
                });
            if harness_matches {
                return Some(&endpoint.entry);
            }
        }
        None
    }

    fn endpoint_for(&self, name: &str) -> Option<&Endpoint> {
        self.entries
            .iter()
            .find(|endpoint| endpoint.entry.name == name)
    }

    /// Each configured endpoint and its deliveries' state, for the daemon
    /// status over the socket.
    pub(crate) fn statuses(&self, state: &AppState) -> Vec<reef_api::v1::WebhookEndpoint> {
        let summaries: HashMap<String, EndpointSummary> = state
            .db
            .webhook_endpoint_summaries()
            .unwrap_or_default()
            .into_iter()
            .map(|summary| (summary.endpoint.clone(), summary))
            .collect();
        self.entries
            .iter()
            .map(|endpoint| {
                let summary = summaries.get(&endpoint.entry.name);
                reef_api::v1::WebhookEndpoint {
                    name: endpoint.entry.name.clone(),
                    address: endpoint.address.clone(),
                    waiting: summary.map_or(0, |summary| summary.waiting),
                    last_status: summary
                        .and_then(|summary| summary.last_status)
                        .map_or(0, u32::from),
                    last_error: summary
                        .and_then(|summary| summary.last_error.clone())
                        .unwrap_or_default(),
                    last_attempt_at: summary
                        .and_then(|summary| summary.last_attempt_at)
                        .map(crate::service::convert::timestamp),
                    quote: endpoint.entry.quote,
                }
            })
            .collect()
    }

    /// Enqueues a waiting row for the instruction `comment_id` just entered
    /// pending, when an entry matches its repository and target harness.
    fn enqueue(
        &self,
        state: &AppState,
        repo: RepoId,
        comment_id: &str,
        entry: &WebhookEntry,
        now: Timestamp,
    ) {
        let first_at = Timestamp(now.0.saturating_add(duration_millis(entry.delay)));
        match state.db.insert_webhook_delivery(
            repo,
            comment_id,
            &entry.name,
            &sign::new_webhook_id(),
            first_at,
            now,
        ) {
            Ok(Some(_)) => self.wake(),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    error = %reef_lib::error::ErrorChain(&error),
                    "cannot record a webhook delivery"
                );
            }
        }
    }

    fn select_for_comment(
        &self,
        state: &AppState,
        repo: RepoId,
        comment_id: &str,
    ) -> Option<WebhookEntry> {
        let comment = state.db.comment(repo, comment_id).ok().flatten()?;
        let record = state.db.repository(repo).ok()?;
        let harness = comment
            .instruction
            .as_ref()
            .and_then(|columns| columns.target_harness.as_deref());
        self.select(&record, harness).cloned()
    }

    /// Whether any `[[webhooks]]` entry is configured.
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Asks the matching entry for a quote when it sets `quote`, for an
    /// instruction awaiting confirmation; `None` when no entry matched, it
    /// does not quote, or the quote could not be attempted.
    pub(crate) async fn quote(
        &self,
        state: &AppState,
        repo: RepoId,
        comment: &CommentRow,
    ) -> Option<(String, quote::Reply)> {
        let record = state.db.repository(repo).ok()?;
        let harness = comment.instruction.as_ref()?.target_harness.as_deref();
        let entry = self.select(&record, harness)?;
        if !entry.quote {
            return None;
        }
        let last_seen = comment
            .instruction
            .as_ref()
            .and_then(|columns| columns.target_client_session.as_deref())
            .and_then(|session| state.db.client_session_last_seen(session).ok().flatten());
        let message =
            crate::comments::messages::comment_message(comment, last_seen, false, false, None);
        let workspace = comment
            .instruction
            .as_ref()
            .and_then(|columns| columns.target_workspace_id.as_deref())
            .and_then(|id| id.parse::<WorkspaceId>().ok())
            .and_then(|id| state.db.workspace(id).ok())
            .filter(|workspace| workspace.repo_id == repo);
        let body =
            payload::instruction_quote(&entry.name, &message, &record, workspace.as_ref()).ok()?;
        let transport = self.transport();
        let timestamp = Timestamp::now().0.div_euclid(1000);
        let reply = quote::ask(entry, &transport, &body, timestamp).await?;
        Some((entry.name.clone(), reply))
    }

    /// The seam at the end of `comments::record`: enqueues for an
    /// instruction entering pending and skips one that left pending.
    pub(crate) fn after_events(&self, state: &AppState, repo: RepoId, rows: &[CommentEventRow]) {
        if self.entries.is_empty() {
            return;
        }
        for row in rows {
            match event_action(row) {
                EventAction::Ignore => {}
                EventAction::Enqueue => {
                    if let Some(entry) = self.select_for_comment(state, repo, &row.comment_id) {
                        self.enqueue(state, repo, &row.comment_id, &entry, Timestamp::now());
                    }
                }
                EventAction::Skip(why) => {
                    if let Err(error) = state.db.skip_webhook_delivery(repo, &row.comment_id, &why)
                    {
                        tracing::warn!(
                            error = %reef_lib::error::ErrorChain(&error),
                            "cannot skip a webhook delivery"
                        );
                    }
                }
            }
        }
    }

    /// Enqueues committed pending instructions with no delivery whose
    /// `confirmed_at` is within [`RECONCILE_WINDOW`].
    fn reconcile(&self, state: &AppState) {
        let now = Timestamp::now();
        let since = Timestamp(now.0.saturating_sub(duration_millis(RECONCILE_WINDOW)));
        let pending = match state
            .db
            .pending_instructions_without_delivery(since, RECONCILE_LIMIT)
        {
            Ok(pending) => pending,
            Err(error) => {
                tracing::warn!(
                    error = %reef_lib::error::ErrorChain(&error),
                    "cannot reconcile webhook deliveries"
                );
                return;
            }
        };
        for (repo, comment_id) in pending {
            if let Some(entry) = self.select_for_comment(state, repo, &comment_id) {
                self.enqueue(state, repo, &comment_id, &entry, now);
            }
        }
    }

    /// Starts the one task when entries exist, after reconciling pending
    /// instructions and giving up waiting rows for endpoints no longer in
    /// config; with no entry it starts nothing, but still gives those up.
    pub(crate) fn start(self: &Arc<Self>, state: &Arc<AppState>) {
        if !self.entries.is_empty() {
            self.reconcile(state);
        }
        self.give_up_removed_endpoints(state);
        if self.entries.is_empty() {
            return;
        }
        self.ensure_running(state);
    }

    /// Gives up every waiting row whose endpoint is no longer configured.
    fn give_up_removed_endpoints(&self, state: &AppState) {
        let endpoints = match state.db.waiting_webhook_endpoints() {
            Ok(endpoints) => endpoints,
            Err(error) => {
                tracing::warn!(
                    error = %reef_lib::error::ErrorChain(&error),
                    "cannot read waiting webhook endpoints"
                );
                return;
            }
        };
        for endpoint in endpoints {
            if self.endpoint_for(&endpoint).is_some() {
                continue;
            }
            let error = format!("the endpoint `{endpoint}` is no longer in config.toml");
            if let Err(error) = state.db.give_up_webhook_deliveries(&endpoint, &error) {
                tracing::warn!(
                    error = %reef_lib::error::ErrorChain(&error),
                    endpoint = %endpoint,
                    "cannot give up webhook deliveries for a removed endpoint"
                );
            }
        }
    }

    fn ensure_running(self: &Arc<Self>, state: &Arc<AppState>) {
        if self.entries.is_empty() {
            return;
        }
        let mut held = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        if held.upgrade().is_some() {
            self.wake.notify_one();
            return;
        }
        let stop = state.shutdown.child_token();
        let shared = Arc::new(Shared {
            _stop: stop.clone().drop_guard(),
        });
        *held = Arc::downgrade(&shared);
        let owner = Arc::clone(&self.shared);
        let mine = Arc::downgrade(&shared);
        let webhooks = Arc::clone(self);
        let state = Arc::clone(state);
        tokio::spawn(async move {
            let _shared = shared;
            run(state, Arc::clone(&webhooks), stop).await;
            let mut held = owner.lock().unwrap_or_else(PoisonError::into_inner);
            if held.ptr_eq(&mine) {
                *held = Weak::new();
            }
        });
    }

    /// Wakes the task, after a new delivery row or a test's `make_due`.
    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    /// How many passes the task has made; a test's window into its cost.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn passes(&self) -> u64 {
        self.passes.load(Ordering::Relaxed)
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) async fn between_attempts<T>(&self, write: impl FnOnce() -> T) -> T {
        let _idle = self.in_flight.write().await;
        write()
    }

    /// Replaces the transport, for a test: `crate::testing::webhooks` builds
    /// one a test server can answer.
    #[cfg(feature = "testing")]
    pub(crate) fn set_transport(&self, transport: Transport) {
        let mut held = self
            .transport
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *held = Arc::new(transport);
    }

    fn transport(&self) -> Arc<Transport> {
        Arc::clone(
            &self
                .transport
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }
}

impl std::fmt::Debug for Webhooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Webhooks")
            .field("entries", &self.entries.len())
            .finish_non_exhaustive()
    }
}

/// The task: due rows grouped by endpoint, each group's rows in order, then
/// sleep until the next recorded attempt; no timer while no row waits.
async fn run(state: Arc<AppState>, webhooks: Arc<Webhooks>, stop: CancellationToken) {
    loop {
        #[cfg(any(test, feature = "testing"))]
        webhooks.passes.fetch_add(1, Ordering::Relaxed);
        let now = Timestamp::now();
        match state.db.due_webhook_deliveries(now, DUE_BATCH) {
            Ok(rows) if rows.is_empty() => {}
            Ok(rows) => {
                let mut groups: BTreeMap<String, Vec<WebhookDeliveryRow>> = BTreeMap::new();
                for row in rows {
                    groups.entry(row.endpoint.clone()).or_default().push(row);
                }
                let batches = groups.into_values().map(|rows| {
                    let state = Arc::clone(&state);
                    let webhooks = Arc::clone(&webhooks);
                    async move {
                        for row in rows {
                            attempt(&state, &webhooks, row).await;
                        }
                    }
                });
                futures::future::join_all(batches).await;
            }
            Err(error) => {
                tracing::warn!(
                    error = %reef_lib::error::ErrorChain(&error),
                    "cannot read due webhook deliveries"
                );
            }
        }
        let next = match state.db.next_webhook_attempt_at() {
            Ok(next) => next,
            Err(error) => {
                tracing::warn!(
                    error = %reef_lib::error::ErrorChain(&error),
                    "cannot read the next webhook attempt"
                );
                Some(Timestamp(Timestamp::now().0.saturating_add(1_000)))
            }
        };
        let sleep = async {
            match next {
                Some(at) => {
                    let now = Timestamp::now();
                    let target = at.max(Timestamp(now.0.saturating_add(1_000)));
                    let wait = Duration::from_millis(u64::try_from(target.0 - now.0).unwrap_or(0));
                    tokio::time::sleep(wait).await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            () = stop.cancelled() => break,
            () = webhooks.wake.notified() => {}
            () = sleep => {}
        }
    }
}

fn skip_reason(comment: Option<&CommentRow>) -> String {
    let Some(row) = comment.filter(|row| row.committed) else {
        return "not pending".to_owned();
    };
    let Some(columns) = row.instruction.as_ref() else {
        return "not pending".to_owned();
    };
    match columns.state.as_str() {
        "delivered" | "running" => format!(
            "taken (channel `{}`)",
            columns.channel.as_deref().unwrap_or("sdk")
        ),
        "cancelled" => format!("cancelled (`{}`)", columns.cause),
        _ => "not pending".to_owned(),
    }
}

fn finish(state: &AppState, row: &WebhookDeliveryRow, outcome: &AttemptOutcome, now: Timestamp) {
    if let Err(error) = state.db.finish_webhook_attempt(&row.id, outcome, now) {
        tracing::warn!(
            error = %reef_lib::error::ErrorChain(&error),
            "cannot record a webhook attempt's outcome"
        );
    }
}

fn retry_or_give_up(
    attempt: u32,
    retry_at: Timestamp,
    status: Option<u16>,
    error: Option<String>,
) -> AttemptOutcome {
    if attempt >= MAX_ATTEMPTS {
        AttemptOutcome::GaveUp {
            status,
            error: error.unwrap_or_else(|| "no 2xx after 7 attempts".to_owned()),
        }
    } else {
        AttemptOutcome::Retry {
            status,
            error,
            next: retry_at,
        }
    }
}

/// One attempt of `row`: the endpoint and instruction are checked, the
/// attempt is recorded, then the message is built, signed and posted.
async fn attempt(state: &AppState, webhooks: &Webhooks, row: WebhookDeliveryRow) {
    let now = Timestamp::now();
    let Some(endpoint) = webhooks.endpoint_for(&row.endpoint) else {
        finish(
            state,
            &row,
            &AttemptOutcome::GaveUp {
                status: row.last_status,
                error: format!(
                    "the endpoint `{}` is no longer in config.toml",
                    row.endpoint
                ),
            },
            now,
        );
        return;
    };
    if row.attempts >= MAX_ATTEMPTS {
        finish(
            state,
            &row,
            &AttemptOutcome::GaveUp {
                status: row.last_status,
                error: "no 2xx after 7 attempts".to_owned(),
            },
            now,
        );
        return;
    }
    let comment = match state.db.comment(row.repo_id, &row.comment_id) {
        Ok(comment) => comment,
        Err(error) => {
            tracing::warn!(
                error = %reef_lib::error::ErrorChain(&error),
                "cannot read a webhook's instruction"
            );
            return;
        }
    };
    let pending = comment.as_ref().is_some_and(|row| {
        row.committed
            && row
                .instruction
                .as_ref()
                .is_some_and(|columns| columns.state == "pending")
    });
    if !pending {
        let why = skip_reason(comment.as_ref());
        finish(state, &row, &AttemptOutcome::Skipped { why }, now);
        return;
    }
    let Some(comment) = comment else {
        return;
    };
    let number = row.attempts.saturating_add(1);
    let retry_at = if number < MAX_ATTEMPTS {
        let jitter = rand::rng().random::<f64>() * 0.2 - 0.1;
        let wait = schedule::retry_wait(number, jitter);
        Timestamp(now.0.saturating_add(duration_millis(wait)))
    } else {
        now
    };
    #[cfg(any(test, feature = "testing"))]
    let _in_flight = webhooks.in_flight.read().await;
    let attempt = match state.db.start_webhook_attempt(&row.id, now, retry_at) {
        Ok(Some(attempt)) => attempt,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(
                error = %reef_lib::error::ErrorChain(&error),
                "cannot record a webhook attempt"
            );
            return;
        }
    };
    let outcome = deliver(
        state, webhooks, endpoint, &row, &comment, attempt, retry_at, now,
    )
    .await;
    let (status, error) = match &outcome {
        AttemptOutcome::Sent { status } => (Some(*status), None),
        AttemptOutcome::Retry { status, error, .. } => (*status, error.clone()),
        AttemptOutcome::GaveUp { status, error } => (*status, Some(error.clone())),
        AttemptOutcome::Skipped { why } => (None, Some(why.clone())),
    };
    tracing::info!(
        endpoint = %row.endpoint,
        address = %endpoint.address,
        attempt,
        status = status.unwrap_or(0),
        error = error.as_deref().unwrap_or(""),
        "webhook attempt"
    );
    finish(state, &row, &outcome, now);
}

#[expect(
    clippy::too_many_arguments,
    reason = "one attempt's context, passed down once"
)]
async fn deliver(
    state: &AppState,
    webhooks: &Webhooks,
    endpoint: &Endpoint,
    row: &WebhookDeliveryRow,
    comment: &CommentRow,
    attempt: u32,
    retry_at: Timestamp,
    now: Timestamp,
) -> AttemptOutcome {
    let secrets = match sign::read_secrets(&endpoint.entry.secret_file) {
        Ok(secrets) => secrets,
        Err(error) => {
            return retry_or_give_up(attempt, retry_at, None, Some(error.to_string()));
        }
    };
    let last_seen = comment
        .instruction
        .as_ref()
        .and_then(|columns| columns.target_client_session.as_deref())
        .and_then(|session| state.db.client_session_last_seen(session).ok().flatten());
    let message =
        crate::comments::messages::comment_message(comment, last_seen, false, false, None);
    let repo = match state.db.repository(row.repo_id) {
        Ok(repo) => repo,
        Err(error) => {
            return retry_or_give_up(attempt, retry_at, None, Some(error.to_string()));
        }
    };
    let workspace = comment
        .instruction
        .as_ref()
        .and_then(|columns| columns.target_workspace_id.as_deref())
        .and_then(|id| id.parse::<WorkspaceId>().ok())
        .and_then(|id| state.db.workspace(id).ok())
        .filter(|workspace| workspace.repo_id == row.repo_id);
    let Ok(body) =
        payload::instruction_pending(&endpoint.entry.name, &message, &repo, workspace.as_ref())
    else {
        return AttemptOutcome::GaveUp {
            status: None,
            error: "the message is over 16 KiB".to_owned(),
        };
    };
    let transport = webhooks.transport();
    let target = match outbound::parse(
        &endpoint.entry.url,
        &outbound::Policy::webhook(endpoint.entry.allow_private),
        &transport,
    )
    .await
    {
        Ok(target) => target,
        Err(refused) => {
            let error = format!("the URL was refused ({})", refused.check());
            return retry_or_give_up(attempt, retry_at, None, Some(error));
        }
    };
    let timestamp = now.0.div_euclid(1000);
    let headers = signed_headers(&secrets, &row.id, timestamp, &body);
    let answer = outbound::post(&target, &headers, &body, &transport, outbound::TIMEOUT).await;
    match answer {
        Ok(answer) => match schedule::verdict(answer.status) {
            schedule::Verdict::Sent => AttemptOutcome::Sent {
                status: answer.status,
            },
            schedule::Verdict::Gone => AttemptOutcome::GaveUp {
                status: Some(410),
                error: "the runner answered 410".to_owned(),
            },
            schedule::Verdict::Slow => {
                let next = answer.retry_after.map_or(retry_at, |wait| {
                    let wait = wait.clamp(Duration::from_secs(1), Duration::from_hours(1));
                    retry_at.max(Timestamp(now.0.saturating_add(duration_millis(wait))))
                });
                if attempt >= MAX_ATTEMPTS {
                    AttemptOutcome::GaveUp {
                        status: Some(answer.status),
                        error: "no 2xx after 7 attempts".to_owned(),
                    }
                } else {
                    AttemptOutcome::Retry {
                        status: Some(answer.status),
                        error: None,
                        next,
                    }
                }
            }
            schedule::Verdict::Retry => {
                retry_or_give_up(attempt, retry_at, Some(answer.status), None)
            }
        },
        Err(error) => {
            retry_or_give_up(attempt, retry_at, None, Some(format!("no answer: {error}")))
        }
    }
}

/// The signed headers every message carries (section 4).
fn signed_headers(
    secrets: &[sign::Secret],
    id: &str,
    timestamp: i64,
    body: &[u8],
) -> Vec<(String, String)> {
    let signature = sign::signature(secrets, id, timestamp, body);
    vec![
        ("content-type".to_owned(), "application/json".to_owned()),
        (
            "user-agent".to_owned(),
            format!("reef/{}", env!("CARGO_PKG_VERSION")),
        ),
        ("webhook-id".to_owned(), id.to_owned()),
        ("webhook-timestamp".to_owned(), timestamp.to_string()),
        ("webhook-signature".to_owned(), signature),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::CommentEventRow;
    use crate::model::RepoId;

    fn event(from: Option<&str>, to: Option<&str>) -> CommentEventRow {
        CommentEventRow {
            repo_id: "aaaa000000000001".parse::<RepoId>().unwrap(),
            from_state: from.map(str::to_owned),
            to_state: to.map(str::to_owned),
            cause: "request".into(),
            channel: Some("hook".into()),
            ..CommentEventRow::blank("aaaa000000000001".parse::<RepoId>().unwrap())
        }
    }

    #[test]
    fn enqueues_only_entries_into_pending() {
        assert_eq!(
            event_action(&event(None, Some("pending"))),
            EventAction::Enqueue
        );
        assert_eq!(
            event_action(&event(Some("awaiting_confirmation"), Some("pending"))),
            EventAction::Enqueue
        );
        assert_eq!(
            event_action(&event(Some("delivered"), Some("pending"))),
            EventAction::Ignore,
            "a release creates nothing"
        );
        assert_eq!(
            event_action(&event(None, Some("awaiting_confirmation"))),
            EventAction::Ignore
        );
        // A note's creation has no instruction state.
        let note = CommentEventRow {
            from_state: None,
            to_state: None,
            ..event(None, None)
        };
        assert_eq!(event_action(&note), EventAction::Ignore, "a note");
        assert_eq!(
            event_action(&event(Some("pending"), Some("delivered"))),
            EventAction::Skip("taken (channel `hook`)".into())
        );
        assert_eq!(
            event_action(&event(Some("pending"), Some("running"))),
            EventAction::Skip("taken (channel `hook`)".into())
        );
        let mut cancelled = event(Some("pending"), Some("cancelled"));
        cancelled.cause = "change_final".into();
        assert_eq!(
            event_action(&cancelled),
            EventAction::Skip("cancelled (`change_final`)".into())
        );
    }
}
