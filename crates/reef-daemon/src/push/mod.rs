//! Web Push for a paired phone (R3.40, ADR 0119): one sender task while a
//! subscription exists, reading the inbox board and telling each device
//! what is news on the raise ledger.
//!
//! The database row is the only per-subscription state. The sender is the
//! only writer of `Cursor`; this module is the only owner of the VAPID key;
//! the board is read-only here. A row's cursor moves only after an accepted
//! message, so a failed send leaves the number and the next pass works the
//! news out again from the board. There is no outbox: a crash between a send
//! and its cursor write sends once more with the same `Topic`, so duplicate
//! banners are possible and losses are not.
//!
//! The task waits for the board rather than polling: idle costs no read and
//! no write (S-420's laptop cost). Only a live row's retry schedules a timer,
//! and never one sooner than [`MIN_WAIT`].

pub(crate) mod crypto;
pub(crate) mod message;
pub(crate) mod plan;

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

#[cfg(any(test, feature = "testing"))]
use std::sync::atomic::{AtomicU64, Ordering};

use reef_client::web::WebPath;
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::daemon::AppState;
use crate::db::push::{Cursor, PushResult, PushRow};
use crate::db::{Db, DbError};
use crate::model::{RepoId, Timestamp};
use crate::outbound::{self, Transport};
use plan::Plan;

pub(crate) use crypto::Vapid;
use message::Notification;

/// A burst settles this long before a pass reads the board.
const SETTLE: Duration = Duration::from_secs(1);
/// A pass is never followed by a shorter wait than this: a deadline already
/// in the past is waited out, not run at once.
const MIN_WAIT: Duration = Duration::from_secs(1);
/// A failing delivery's first retry, doubled to [`MAX_BACKOFF`].
const FIRST_BACKOFF: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_hours(1);
/// A 400 or 3xx is tried hourly.
const HARD_RETRY: Duration = Duration::from_hours(1);
/// A failing subscription goes this long after its first failure.
const DELETE_AFTER: Duration = Duration::from_hours(7 * 24);
/// A subscription gets this many messages an hour, then one summary.
const PER_HOUR: u32 = 60;
const HOUR: Duration = Duration::from_hours(1);
/// The JWT is signed this long after first use.
const JWT_REUSE: Duration = Duration::from_hours(6);
/// `TTL` in the push's headers: a need from yesterday is noise.
const TTL: u32 = 43_200;

/// A push subscription's or sender's failure.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PushError {
    /// `[remote] push = false`, or no `[remote] origin`.
    #[error("push is off")]
    Off,
    /// A caller that is not a paired device.
    #[error("{method} is a paired device's own call")]
    DeviceRequired {
        /// The RPC.
        method: &'static str,
    },
    /// A URL the outbound guard refuses.
    #[error("the push endpoint is refused ({check})")]
    EndpointRefused {
        /// `outbound::Refused::check`.
        check: &'static str,
    },
    /// A subscription key that is not its size.
    #[error("the subscription's {field} is not its size")]
    InvalidKeys {
        /// `p256dh` or `auth`.
        field: &'static str,
    },
    /// The VAPID key file does not parse or sign.
    #[error("the VAPID key at {} {problem}", path.display())]
    Key {
        /// `<state>/remote/push.pem`, or the directory.
        path: PathBuf,
        /// What is wrong.
        problem: String,
    },
    /// The VAPID key file could not be read or written.
    #[error("cannot read or write the VAPID key at {}", path.display())]
    KeyIo {
        /// The file.
        path: PathBuf,
        /// The error.
        #[source]
        source: io::Error,
    },
    /// The random source failed.
    #[error("the random source failed")]
    Random,
    /// The phone's keys cannot make a shared secret.
    #[error("the subscription's keys are not usable")]
    Keys,
    /// The message does not fit the padding.
    #[error("a push message of {length} bytes is over the {limit}-byte plaintext")]
    MessageTooLong {
        /// The plaintext's length.
        length: usize,
        /// The bound.
        limit: usize,
    },
    /// A subscription row's query failed.
    #[error(transparent)]
    Db(#[from] DbError),
}

impl PushError {
    /// The reason and its metadata (ADR 0029).
    pub(crate) fn reason(&self) -> (&'static str, Vec<(&'static str, String)>) {
        use reef_api::error as reason;
        match self {
            PushError::Off => (reason::PUSH_OFF, Vec::new()),
            PushError::DeviceRequired { method } => (
                reason::DEVICE_REQUIRED,
                vec![("method", (*method).to_owned())],
            ),
            PushError::EndpointRefused { check } => (
                reason::PUSH_ENDPOINT_REFUSED,
                vec![("check", (*check).to_owned())],
            ),
            PushError::InvalidKeys { field } => (
                reason::INVALID_PUSH_KEYS,
                vec![("field", (*field).to_owned())],
            ),
            _ => ("", Vec::new()),
        }
    }
}

impl reef_lib::error::Classify for PushError {
    fn kind(&self) -> reef_lib::error::ErrorKind {
        use reef_lib::error::ErrorKind;
        match self {
            PushError::Off => ErrorKind::Conflict,
            PushError::DeviceRequired { .. } => ErrorKind::PermissionDenied,
            PushError::EndpointRefused { .. } | PushError::InvalidKeys { .. } => {
                ErrorKind::InvalidArgument
            }
            PushError::Key { .. }
            | PushError::KeyIo { .. }
            | PushError::Db(_)
            | PushError::Random
            | PushError::Keys
            | PushError::MessageTooLong { .. } => ErrorKind::Internal,
        }
    }
}

impl crate::error::Advise for PushError {
    fn advice(&self) -> Option<crate::error::Advice> {
        use crate::error::Advice;
        match self {
            PushError::Off => Some(Advice::run(
                "Turn push on: set `[remote] push = true` and `[remote] origin` in the daemon's config.toml, then restart the daemon.",
                ["reef", "config", "show"],
            )),
            PushError::EndpointRefused { .. } => Some(Advice::hint(
                "The phone's push service must be one Reef allows: Chrome's, Firefox's, Safari's or Edge's, over https.",
            )),
            PushError::InvalidKeys { .. } => Some(Advice::hint(
                "Turn notifications off and on again on the phone, so it sends a new subscription.",
            )),
            _ => None,
        }
    }
}

/// A row's last delivery, as the API reports it.
fn delivery_of(row: &PushRow) -> reef_api::v1::PushDelivery {
    use reef_api::v1::PushDelivery;
    let sent_at = row.last_sent_at.map(|at| prost_types::Timestamp {
        seconds: at.0 / 1000,
        nanos: i32::try_from((at.0 % 1000) * 1_000_000).unwrap_or(0),
    });
    PushDelivery {
        sent_at,
        status: i32::from(row.last_status.unwrap_or(0)),
        error: row.last_error.clone().unwrap_or_default(),
        failing_since: row.failing_since.map(|at| prost_types::Timestamp {
            seconds: at.0 / 1000,
            nanos: i32::try_from((at.0 % 1000) * 1_000_000).unwrap_or(0),
        }),
    }
}

/// The VAPID JWT kept for reuse.
struct Jwt {
    audience: String,
    header: String,
    signed_at: Instant,
}

/// The daemon's push sender: the one task, the one key, and its wake.
pub(crate) struct Push {
    shared: Arc<Mutex<Weak<Shared>>>,
    wake: Arc<Notify>,
    vapid: Mutex<Option<Arc<Vapid>>>,
    jwt: Mutex<Option<Jwt>>,
    transport: Mutex<Arc<Transport>>,
    /// How many passes this daemon's task has made, for a test that says a
    /// wait the rows no longer need does not keep it busy.
    #[cfg(any(test, feature = "testing"))]
    passes: Arc<AtomicU64>,
}

impl Default for Push {
    fn default() -> Push {
        Push {
            shared: Arc::new(Mutex::new(Weak::new())),
            wake: Arc::new(Notify::new()),
            vapid: Mutex::new(None),
            jwt: Mutex::new(None),
            transport: Mutex::new(Arc::new(Transport::default())),
            #[cfg(any(test, feature = "testing"))]
            passes: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl std::fmt::Debug for Push {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Push").finish_non_exhaustive()
    }
}

/// What the task holds alive; dropped when the task ends.
struct Shared {
    _stop: DropGuard,
}

impl Push {
    /// Whether push is on: `[remote] origin` is set and `[remote] push` is
    /// true.
    pub(crate) fn available(state: &AppState) -> bool {
        state.config.file.remote.push && state.config.file.remote.origin().is_some()
    }

    /// The VAPID key, made on first use.
    pub(crate) fn vapid(&self, state: &AppState) -> Result<Arc<Vapid>, PushError> {
        let mut held = self.vapid.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(key) = held.as_ref() {
            return Ok(Arc::clone(key));
        }
        let key = Arc::new(Vapid::load_or_create(&state.config.paths.remote)?);
        *held = Some(Arc::clone(&key));
        Ok(key)
    }

    /// The number of stored subscriptions; a test's window into the task.
    pub(crate) fn subscriptions(state: &AppState) -> Result<usize, PushError> {
        Ok(state.db.push_subscriptions()?.len())
    }

    /// How many passes the task has made; a test's window into its cost.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn passes(&self) -> u64 {
        self.passes.load(Ordering::Relaxed)
    }

    /// Starts the one task if a subscription exists and none runs.
    pub(crate) fn start(self: &Arc<Self>, state: &Arc<AppState>) {
        if !Self::available(state) {
            return;
        }
        match Self::subscriptions(state) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        self.ensure_running(state);
    }

    /// Starts the task, or wakes the one that runs.
    pub(crate) fn ensure_running(self: &Arc<Self>, state: &Arc<AppState>) {
        if !Self::available(state) {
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
        let push = Arc::clone(self);
        let state = Arc::clone(state);
        tokio::spawn(async move {
            let _shared = shared;
            run(state, Arc::clone(&push), stop).await;
            let mut held = owner.lock().unwrap_or_else(PoisonError::into_inner);
            if held.ptr_eq(&mine) {
                *held = Weak::new();
            }
        });
    }

    /// A token ended: its subscription goes and the task wakes.
    pub(crate) fn ended(&self, db: &Db, token_id: &str) {
        match db.delete_push_subscription(token_id) {
            Ok(_) => self.wake.notify_one(),
            Err(error) => {
                tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "could not delete a push subscription");
            }
        }
    }

    /// Wakes the task, after a subscription was deleted or added.
    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    /// Checks a subscription's endpoint now, as it is checked again at
    /// every send.
    pub(crate) async fn check_endpoint(&self, url: &str) -> Result<(), PushError> {
        let transport = self.transport();
        outbound::parse(url, &outbound::Policy::PUSH, &transport)
            .await
            .map(drop)
            .map_err(|refused| PushError::EndpointRefused {
                check: refused.check(),
            })
    }

    /// Replaces the transport, for a test: `crate::testing::push` builds one
    /// a test server can answer.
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

    /// What a device's push status is. `GetPushStatus` is this, and a test
    /// calls it for another key.
    pub(crate) fn status(
        &self,
        state: &AppState,
        token_id: &str,
    ) -> Result<reef_api::v1::GetPushStatusResponse, PushError> {
        use reef_api::v1::GetPushStatusResponse;
        if !Self::available(state) {
            return Ok(GetPushStatusResponse {
                message: "Push is off on this daemon.".to_owned(),
                ..GetPushStatusResponse::default()
            });
        }
        let key = self.vapid(state)?;
        let row = state.db.push_subscription(token_id)?;
        let current = row
            .as_ref()
            .filter(|row| row.vapid_key == key.fingerprint());
        let (message, last) = match (current, row.as_ref()) {
            (Some(row), _) => (
                row.last_error
                    .clone()
                    .unwrap_or_else(|| "Notifications are on".to_owned()),
                row.last_sent_at.map(|_| delivery_of(row)),
            ),
            (None, Some(_)) => (
                "Notifications stopped. Turn them on again.".to_owned(),
                None,
            ),
            (None, None) => (String::new(), None),
        };
        Ok(GetPushStatusResponse {
            available: true,
            application_server_key: key.public_base64(),
            subscribed: current.is_some(),
            last,
            message,
        })
    }

    /// The `Authorization` header for `audience`, reused for six hours.
    fn authorization(&self, key: &Vapid, audience: &str) -> Result<String, PushError> {
        let now = Instant::now();
        let mut held = self.jwt.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(jwt) = held.as_ref()
            && jwt.audience == audience
            && now.duration_since(jwt.signed_at) < JWT_REUSE
        {
            return Ok(jwt.header.clone());
        }
        let life = i64::try_from(crypto::JWT_LIFE_SECS).unwrap_or(0);
        let exp = Timestamp::now().0 / 1000 + life;
        let header = key.authorization(audience, u64::try_from(exp).unwrap_or(0))?;
        *held = Some(Jwt {
            audience: audience.to_owned(),
            header: header.clone(),
            signed_at: now,
        });
        Ok(header)
    }

    /// Sends the welcome and records its delivery.
    pub(crate) async fn welcome(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        row: &PushRow,
    ) -> Result<(PushResult, String), PushError> {
        let origin = state.config.file.remote.origin.clone();
        let notification = Notification {
            title: "Notifications are on".to_owned(),
            body: "Reef".to_owned(),
            navigate: origin.clone(),
        };
        let delivery = match self.deliver(state, row, &notification, "welcome").await {
            Ok(delivery) => delivery,
            Err(error) => {
                let result = Push::record(row, Some(error.to_string()), 0);
                state.db.set_push_result(&row.id, &result)?;
                return Ok((result, error.to_string()));
            }
        };
        let Delivered {
            result, message, ..
        } = delivery;
        if result.status == 404 || result.status == 410 {
            state.db.delete_push_subscription(&row.token_id)?;
        } else {
            state.db.set_push_result(&row.id, &result)?;
        }
        Ok((result, message))
    }

    /// One message's delivery, and the sentence for the person.
    #[expect(
        clippy::too_many_lines,
        reason = "one message's headers, answer and words, in one place"
    )]
    async fn deliver(
        &self,
        state: &AppState,
        row: &PushRow,
        notification: &Notification,
        item: &str,
    ) -> Result<Delivered, PushError> {
        let key = self.vapid(state)?;
        let transport = self.transport();
        let target = outbound::parse(&row.endpoint, &outbound::Policy::PUSH, &transport)
            .await
            .map_err(|refused| PushError::EndpointRefused {
                check: refused.check(),
            })?;
        let body = message::encrypt(
            &crypto::Keys {
                p256dh: &row.p256dh,
                auth: &row.auth,
            },
            notification,
        )?;
        let authorization = self.authorization(&key, &target.origin)?;
        let topic = crypto::topic(&row.auth, item);
        let headers = vec![
            ("Authorization".to_owned(), authorization),
            ("Content-Encoding".to_owned(), "aes128gcm".to_owned()),
            (
                "Content-Type".to_owned(),
                "application/octet-stream".to_owned(),
            ),
            ("TTL".to_owned(), TTL.to_string()),
            ("Urgency".to_owned(), "high".to_owned()),
            ("Topic".to_owned(), topic),
            (
                "User-Agent".to_owned(),
                format!("reef/{}", env!("CARGO_PKG_VERSION")),
            ),
        ];
        let answer = outbound::post(
            &target,
            &headers,
            &body.bytes,
            &transport,
            outbound::TIMEOUT,
        )
        .await;
        let now = Timestamp::now();
        match answer {
            Ok(answer) => {
                let verdict = outbound::classify(answer.status, answer.retry_after);
                tracing::info!(
                    host = %target.host,
                    status = answer.status,
                    "sent a push"
                );
                let result = match verdict {
                    outbound::Verdict::Accepted => PushResult {
                        sent_at: now,
                        status: answer.status,
                        error: None,
                        failing_since: None,
                    },
                    outbound::Verdict::Gone => PushResult {
                        sent_at: now,
                        status: answer.status,
                        error: Some("Notifications stopped".to_owned()),
                        failing_since: row.failing_since,
                    },
                    outbound::Verdict::Slow(_) => PushResult {
                        sent_at: now,
                        status: answer.status,
                        error: Some("The push service asked to wait".to_owned()),
                        failing_since: row.failing_since,
                    },
                    outbound::Verdict::Failing => PushResult {
                        sent_at: now,
                        status: answer.status,
                        error: Some(format!(
                            "The push service refused it (HTTP {})",
                            answer.status
                        )),
                        failing_since: Some(row.failing_since.unwrap_or(now)),
                    },
                };
                let message = match verdict {
                    outbound::Verdict::Accepted => "Notifications are on".to_owned(),
                    outbound::Verdict::Gone | outbound::Verdict::Failing => result
                        .error
                        .clone()
                        .unwrap_or_else(|| "Notifications stopped".to_owned()),
                    outbound::Verdict::Slow(_) => "The push service asked to wait".to_owned(),
                };
                let wait = match verdict {
                    outbound::Verdict::Slow(wait) => Some(wait),
                    _ => None,
                };
                Ok(Delivered {
                    result,
                    message,
                    wait,
                })
            }
            Err(error) => {
                tracing::warn!(
                    host = %target.host,
                    problem = %error.problem,
                    "a push went unanswered"
                );
                let result = PushResult {
                    sent_at: now,
                    status: 0,
                    error: Some("The push service could not be reached".to_owned()),
                    failing_since: Some(row.failing_since.unwrap_or(now)),
                };
                Ok(Delivered {
                    result,
                    message: "The push service could not be reached".to_owned(),
                    wait: None,
                })
            }
        }
    }

    fn record(row: &PushRow, error: Option<String>, status: u16) -> PushResult {
        PushResult {
            sent_at: Timestamp::now(),
            status,
            error,
            failing_since: Some(row.failing_since.unwrap_or_else(Timestamp::now)),
        }
    }
}

/// One message's delivery.
struct Delivered {
    result: PushResult,
    message: String,
    wait: Option<Duration>,
}

/// The task: one board watcher, the subscriptions, and their retries.
async fn run(state: Arc<AppState>, push: Arc<Push>, stop: CancellationToken) {
    let mut watch = state.inbox.watch(&state);
    let mut retry: BTreeMap<String, Instant> = BTreeMap::new();
    let mut backoff: HashMap<String, Duration> = HashMap::new();
    let mut caps: HashMap<String, Cap> = HashMap::new();
    loop {
        match state.db.push_subscriptions() {
            Ok(rows) if rows.is_empty() => break,
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot read push subscriptions");
                break;
            }
        }
        if !Push::available(&state) {
            break;
        }
        {
            let board = watch.board.borrow().clone();
            if board.ready {
                pass(&state, &push, &board, &mut retry, &mut backoff, &mut caps).await;
            }
        }
        // A deadline already in the past is waited out rather than run at
        // once: a pass that ran long, or a retry a row no longer needs, must
        // not turn the loop into a spin.
        let next = retry.values().min().copied();
        let sleep = async {
            match next {
                Some(at) => {
                    tokio::time::sleep_until(at.max(Instant::now() + MIN_WAIT)).await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            () = stop.cancelled() => break,
            () = push.wake.notified() => {}
            changed = watch.board.changed() => {
                if changed.is_err() {
                    break;
                }
                tokio::select! {
                    () = stop.cancelled() => break,
                    () = tokio::time::sleep(SETTLE) => {}
                }
            }
            () = sleep => {}
        }
    }
}

/// One subscription's hourly budget: at most [`PER_HOUR`] messages, then one
/// summary of everything new until the hour turns.
struct Cap {
    start: Instant,
    count: u32,
    /// Whether this hour's overflow summary was accepted. A summary over more
    /// than three items in one pass is not one, so it spends nothing here.
    overflowed: bool,
}

impl Cap {
    fn new(now: Instant) -> Cap {
        Cap {
            start: now,
            count: 0,
            overflowed: false,
        }
    }

    /// Books one accepted message, and the hour's one overflow summary when
    /// it was that. A summary over more than three items in one pass is not
    /// one, so it never sets the flag.
    fn accepted(&mut self, overflow: bool) {
        self.count += 1;
        self.overflowed |= overflow;
    }

    /// What this pass may send in place of `plan`: the plan itself, one
    /// summary over its news when the hour's messages are spent, or nothing
    /// once that summary went.
    fn allow(
        &mut self,
        now: Instant,
        plan: Plan,
        cursor: Option<Cursor>,
        epoch: &str,
    ) -> Option<Allowed> {
        if now.duration_since(self.start) >= HOUR {
            *self = Cap::new(now);
        }
        if self.count < PER_HOUR {
            return Some(Allowed {
                plan,
                cursor,
                overflow: false,
            });
        }
        if self.overflowed {
            return None;
        }
        let mut news = plan.news().to_vec();
        if news.is_empty() {
            return None;
        }
        news.sort_by(|a, b| (a.raise, &a.key).cmp(&(b.raise, &b.key)));
        let cursor = Cursor {
            epoch: epoch.to_owned(),
            through: news.iter().map(|item| item.raise).max().unwrap_or(0),
        };
        Some(Allowed {
            plan: Plan::Summary(news),
            cursor: Some(cursor),
            overflow: true,
        })
    }
}

/// What one pass may send for a subscription.
struct Allowed {
    plan: Plan,
    cursor: Option<Cursor>,
    /// Whether this is the hour's overflow summary.
    overflow: bool,
}

/// One pass over the newest board, for every subscription.
#[expect(
    clippy::too_many_lines,
    reason = "one pass, per subscription, in raise order"
)]
async fn pass(
    state: &Arc<AppState>,
    push: &Arc<Push>,
    board: &crate::service::inbox::watch::Board,
    retry: &mut BTreeMap<String, Instant>,
    backoff: &mut HashMap<String, Duration>,
    caps: &mut HashMap<String, Cap>,
) {
    let rows = match state.db.push_subscriptions() {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot read push subscriptions");
            return;
        }
    };
    reap(rows.iter().map(|row| row.id.as_str()), retry, backoff, caps);
    if rows.is_empty() {
        return;
    }
    #[cfg(any(test, feature = "testing"))]
    push.passes.fetch_add(1, Ordering::Relaxed);
    let key = match push.vapid(state) {
        Ok(key) => key,
        Err(error) => {
            tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot load the VAPID key");
            return;
        }
    };
    let epoch = match crate::service::inbox::raise_epoch(state) {
        Ok(epoch) => epoch,
        Err(error) => {
            tracing::warn!(error = %error, "cannot read the raise epoch");
            return;
        }
    };
    let names = names(state);
    let origin = state.config.file.remote.origin.clone();
    let mut items = Vec::new();
    let mut through = 0_u64;
    for (repo, board) in &board.repos {
        through = through.max(board.raised_through);
        for item in board.items.values() {
            through = through.max(item.raised);
            if item.bucket() != reef_api::v1::InboxBucket::NeedsYouNow {
                continue;
            }
            items.push(plan::News {
                key: item.key.clone(),
                repo_id: repo.as_hex(),
                headline: item.headline.clone(),
                raise: item.raised,
            });
        }
    }
    let now = Timestamp::now();
    let now_instant = Instant::now();
    for row in rows {
        if retry.get(&row.id).is_some_and(|at| *at > now_instant) {
            continue;
        }
        if row.vapid_key != key.fingerprint() {
            continue;
        }
        if let Some(since) = row.failing_since
            && now.0.saturating_sub(since.0) >= crate::model::duration_millis(DELETE_AFTER)
        {
            if let Err(error) = state.db.delete_push_subscription(&row.token_id) {
                tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot delete a failing push subscription");
            }
            continue;
        }
        let (plan, cursor) = plan::plan(
            board.ready,
            &epoch,
            row.cursor.as_ref(),
            through,
            items.iter().cloned(),
        );
        if let Some(cursor) = &cursor {
            // The first ready board and another epoch move the number with
            // nothing sent.
            if plan == Plan::Quiet {
                if let Err(error) = state.db.set_push_cursor(&row.id, cursor) {
                    tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot write a push cursor");
                }
                continue;
            }
        }
        let cap = caps
            .entry(row.id.clone())
            .or_insert_with(|| Cap::new(now_instant));
        let Some(Allowed {
            plan,
            cursor,
            overflow,
        }) = cap.allow(now_instant, plan, cursor, &epoch)
        else {
            continue;
        };
        match plan {
            Plan::Quiet => {}
            Plan::Items(news) => {
                for item in news {
                    cap.accepted(false);
                    let notification = item_notification(&origin, &names, &item);
                    let sent = push.deliver(state, &row, &notification, &item.key).await;
                    match sent {
                        Ok(delivered)
                            if delivered.result.status == 404 || delivered.result.status == 410 =>
                        {
                            if let Err(error) = state.db.delete_push_subscription(&row.token_id) {
                                tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot delete a gone push subscription");
                            }
                            break;
                        }
                        Ok(delivered) if delivered.result.error.is_none() => {
                            if let Err(error) = state.db.set_push_result(&row.id, &delivered.result)
                            {
                                tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot record a push result");
                            }
                            let cursor = Cursor {
                                epoch: epoch.clone(),
                                through: item.raise,
                            };
                            if let Err(error) = state.db.set_push_cursor(&row.id, &cursor) {
                                tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot write a push cursor");
                            }
                            retry.remove(&row.id);
                            backoff.remove(&row.id);
                        }
                        Ok(delivered) => {
                            if let Err(error) = state.db.set_push_result(&row.id, &delivered.result)
                            {
                                tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot record a push result");
                            }
                            schedule(
                                &row.id,
                                delivered.result.status,
                                delivered.wait,
                                retry,
                                backoff,
                                now_instant,
                            );
                            break;
                        }
                        Err(error) => {
                            tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "a push failed");
                            let result = Push::record(&row, Some(error.to_string()), 0);
                            if let Err(error) = state.db.set_push_result(&row.id, &result) {
                                tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot record a push result");
                            }
                            schedule(&row.id, 0, None, retry, backoff, now_instant);
                            break;
                        }
                    }
                }
            }
            Plan::Summary(news) => {
                if news.is_empty() {
                    continue;
                }
                let notification = Notification {
                    title: summary_title(news.len()),
                    body: "Reef".to_owned(),
                    navigate: origin.clone(),
                };
                let item = format!("summary:{}", cursor.as_ref().map_or(0, |c| c.through));
                let sent = push.deliver(state, &row, &notification, &item).await;
                match sent {
                    Ok(delivered)
                        if delivered.result.status == 404 || delivered.result.status == 410 =>
                    {
                        if let Err(error) = state.db.delete_push_subscription(&row.token_id) {
                            tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot delete a gone push subscription");
                        }
                    }
                    Ok(delivered) if delivered.result.error.is_none() => {
                        if let Err(error) = state.db.set_push_result(&row.id, &delivered.result) {
                            tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot record a push result");
                        }
                        if let Some(cursor) = cursor
                            && let Err(error) = state.db.set_push_cursor(&row.id, &cursor)
                        {
                            tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot write a push cursor");
                        }
                        // A refused overflow summary is tried again; an
                        // accepted one spends the hour's.
                        cap.accepted(overflow);
                        retry.remove(&row.id);
                        backoff.remove(&row.id);
                    }
                    Ok(delivered) => {
                        if let Err(error) = state.db.set_push_result(&row.id, &delivered.result) {
                            tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot record a push result");
                        }
                        schedule(
                            &row.id,
                            delivered.result.status,
                            delivered.wait,
                            retry,
                            backoff,
                            now_instant,
                        );
                    }
                    Err(error) => {
                        tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "a push failed");
                        let result = Push::record(&row, Some(error.to_string()), 0);
                        if let Err(error) = state.db.set_push_result(&row.id, &result) {
                            tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot record a push result");
                        }
                        schedule(&row.id, 0, None, retry, backoff, now_instant);
                    }
                }
            }
        }
    }
}

/// Forgets the retry, backoff and cap of every row that is gone: a row is
/// deleted by an unpair, a revoke, a re-subscribe, the 7-day delete or a 404,
/// and its wait must not outlive it, or the task wakes for a deadline no row
/// needs.
fn reap<'a>(
    live: impl Iterator<Item = &'a str>,
    retry: &mut BTreeMap<String, Instant>,
    backoff: &mut HashMap<String, Duration>,
    caps: &mut HashMap<String, Cap>,
) {
    let live: std::collections::BTreeSet<&str> = live.collect();
    retry.retain(|id, _| live.contains(id.as_str()));
    backoff.retain(|id, _| live.contains(id.as_str()));
    caps.retain(|id, _| live.contains(id.as_str()));
}

/// When to try this subscription again.
fn schedule(
    id: &str,
    status: u16,
    retry_after: Option<Duration>,
    retry: &mut BTreeMap<String, Instant>,
    backoff: &mut HashMap<String, Duration>,
    now: Instant,
) {
    let wait = match status {
        429 => retry_after.unwrap_or(Duration::from_mins(1)),
        400 | 403 | 405 | 413 | 300..=399 => HARD_RETRY,
        _ => {
            let current = backoff
                .get(id)
                .map_or(FIRST_BACKOFF, |wait| (*wait * 2).min(MAX_BACKOFF));
            backoff.insert(id.to_owned(), current);
            current
        }
    };
    retry.insert(id.to_owned(), now + wait);
}

/// The board's repositories by name: a root's last part, as the desktop
/// names them.
fn names(state: &AppState) -> BTreeMap<RepoId, String> {
    state
        .db
        .repositories()
        .unwrap_or_default()
        .into_iter()
        .map(|repo| {
            let name = repo.root.file_name().map_or_else(
                || repo.id.as_hex(),
                |name| name.to_string_lossy().into_owned(),
            );
            (repo.id, name)
        })
        .collect()
}

fn item_notification(
    origin: &str,
    names: &BTreeMap<RepoId, String>,
    item: &plan::News,
) -> Notification {
    let repo = item.repo_id.parse().ok();
    let body = repo
        .and_then(|repo: RepoId| names.get(&repo).cloned())
        .unwrap_or_else(|| item.repo_id.chars().take(8).collect());
    let navigate = repo
        .and_then(|_| WebPath::item(&item.repo_id, &item.key))
        .map_or_else(|| origin.to_owned(), |path| format!("{origin}{path}"));
    Notification {
        title: item.headline.clone(),
        body,
        navigate,
    }
}

fn summary_title(count: usize) -> String {
    format!("{count} things need you")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_summary_counts_every_item() {
        assert_eq!(summary_title(4), "4 things need you");
    }

    #[test]
    fn a_status_schedules_its_retry() {
        let now = Instant::now();
        let mut retry = BTreeMap::new();
        let mut backoff = HashMap::new();
        schedule("psh_a", 500, None, &mut retry, &mut backoff, now);
        assert_eq!(retry["psh_a"], now + FIRST_BACKOFF);
        schedule("psh_a", 500, None, &mut retry, &mut backoff, now);
        assert_eq!(retry["psh_a"], now + FIRST_BACKOFF * 2);
        schedule(
            "psh_a",
            429,
            Some(Duration::from_secs(90)),
            &mut retry,
            &mut backoff,
            now,
        );
        assert_eq!(retry["psh_a"], now + Duration::from_secs(90));
        schedule("psh_a", 403, None, &mut retry, &mut backoff, now);
        assert_eq!(retry["psh_a"], now + HARD_RETRY);
    }

    // Review: a row deleted while its retry waits leaves no state behind, so
    // no deadline no row needs can wake the task.
    #[test]
    fn a_gone_rows_wait_is_reaped() {
        let now = Instant::now();
        let mut retry = BTreeMap::from([
            ("psh_gone".to_owned(), now),
            ("psh_here".to_owned(), now + FIRST_BACKOFF),
        ]);
        let mut backoff = HashMap::from([
            ("psh_gone".to_owned(), FIRST_BACKOFF),
            ("psh_here".to_owned(), FIRST_BACKOFF),
        ]);
        let mut caps = HashMap::from([
            ("psh_gone".to_owned(), Cap::new(now)),
            ("psh_here".to_owned(), Cap::new(now)),
        ]);
        reap(
            ["psh_here"].into_iter(),
            &mut retry,
            &mut backoff,
            &mut caps,
        );
        assert_eq!(retry.keys().collect::<Vec<_>>(), ["psh_here"]);
        assert_eq!(backoff.keys().collect::<Vec<_>>(), ["psh_here"]);
        assert_eq!(caps.keys().collect::<Vec<_>>(), ["psh_here"]);
        // No row at all leaves no wait, which is what the task sleeps on.
        reap(std::iter::empty(), &mut retry, &mut backoff, &mut caps);
        assert!(retry.is_empty() && backoff.is_empty() && caps.is_empty());
    }

    #[test]
    fn the_summary_threshold_is_the_desktops() {
        assert_eq!(plan::SUMMARY_OVER, 3);
    }

    // Review R1: the hour's one overflow summary has its own flag. A summary
    // over four items in one pass is not that one, so 59 more messages still
    // leave the 61st raise its summary; a spent hour then sends nothing.
    #[test]
    fn the_overflow_summary_is_its_own_flag() {
        let now = Instant::now();
        let cursor = |through: u64| Cursor {
            epoch: "e".to_owned(),
            through,
        };
        let news = |raise: u64| plan::News {
            key: format!("item:{raise}"),
            repo_id: String::new(),
            headline: String::new(),
            raise,
        };
        let mut cap = Cap::new(now);
        let four = Plan::Summary((1..=4).map(news).collect());
        let first = cap.allow(now, four, Some(cursor(4)), "e").unwrap();
        assert!(!first.overflow, "four at once are the plan's own summary");
        cap.accepted(first.overflow);
        for raise in 5..=63 {
            let allowed = cap
                .allow(
                    now,
                    Plan::Items(vec![news(raise)]),
                    Some(cursor(raise)),
                    "e",
                )
                .unwrap();
            assert!(!allowed.overflow);
            cap.accepted(allowed.overflow);
        }
        assert_eq!(cap.count, 60);
        let over = cap
            .allow(now, Plan::Items(vec![news(64)]), Some(cursor(64)), "e")
            .unwrap();
        assert!(over.overflow, "the 61st message is one summary");
        assert!(matches!(&over.plan, Plan::Summary(news) if news.len() == 1));
        assert_eq!(over.cursor.unwrap().through, 64);
        cap.accepted(over.overflow);
        assert!(
            cap.allow(now, Plan::Items(vec![news(65)]), Some(cursor(65)), "e")
                .is_none(),
            "one summary an hour"
        );
        // The hour turns and the budget comes back.
        let again = cap
            .allow(
                now + HOUR,
                Plan::Items(vec![news(66)]),
                Some(cursor(66)),
                "e",
            )
            .unwrap();
        assert!(!again.overflow);
        assert_eq!(cap.count, 0);
    }
}
