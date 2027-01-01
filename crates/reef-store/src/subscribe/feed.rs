//! The replica's `LISTEN` connection and what it has the replica read again:
//! the tokens, the notes of revoked tokens, and the signing key. The tokens and
//! the key are also read on a timer, so a notice that is lost only delays them.
//! A connection stays with the server it was made to, also one that a failover
//! has left, so the reading keeps none: each pass makes its own, outside the
//! pool, which goes where the database's address points now. Where none can be made it takes a pooled one. A replica whose
//! last good read is old refuses every call.
//!
//! A connection that was lost may have missed a revocation, and the database it
//! comes back to may have been put back to before one. So the bucket's notes
//! are listed again before a read of the tokens is judged by, and before every
//! such read while nothing listens. Where they cannot be listed the tokens are
//! not taken, and age until every call is refused.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use prometheus_client::metrics::counter::Counter;
use ring::rand::{SecureRandom as _, SystemRandom};

use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

use crate::auth::{READ_LIMIT, Tokens};
use crate::bucket::BucketError;
use crate::clock::Clock;
use crate::db::tokens::TokenRow;
use crate::db::{self, Database, DbError, Pool, Session};
use crate::kept::Kept;
use crate::keys::Keks;
use crate::owner::{Held, LEASE, Owner, STEP_LIMIT};
use crate::store::system_time;

/// The channel every notice is sent on.
const CHANNEL: &str = "reef_store";
/// Between two tries at the `LISTEN` connection, doubling. Readiness waits for
/// the connection, so the last is short: a replica whose database is back has
/// to be back within seconds.
const FIRST_RETRY: Duration = Duration::from_millis(100);
const LAST_RETRY: Duration = Duration::from_secs(1);
/// How often the reading looks at the clock, which is also how soon it tries
/// again after a read that failed.
const TICK: Duration = Duration::from_secs(1);
/// How much of a read's limit goes to making a connection of its own before it
/// takes a pooled one.
const OWN_CONNECTION_WAIT: Duration = Duration::from_secs(2);

/// What has to be read again, and whether it can be. A notice already waiting
/// covers the next one.
#[derive(Default)]
pub(crate) struct Notices {
    tokens: Notify,
    key: Notify,
    /// Which connection listens, counted from 1; 0 while none does.
    connection: AtomicU64,
    key_unusable: AtomicBool,
}

impl Notices {
    /// Whether the connection that listens is up.
    pub(crate) fn listening(&self) -> bool {
        self.connection() != 0
    }

    fn connection(&self) -> u64 {
        self.connection.load(Ordering::Relaxed)
    }

    /// Whether the signing key could be opened when it was last read.
    pub(crate) fn key_usable(&self) -> bool {
        !self.key_unusable.load(Ordering::Relaxed)
    }
}

/// Listens for notices for as long as it runs. `ping` is how often an idle
/// connection is asked whether it still answers.
pub(crate) async fn listen(
    database: Database,
    notices: Arc<Notices>,
    ping: Duration,
    connections: Counter,
) {
    let mut wait = FIRST_RETRY;
    let mut failing = false;
    let mut made = 0;
    loop {
        match database.listen(CHANNEL).await {
            Ok((session, mut payloads)) => {
                wait = FIRST_RETRY;
                failing = false;
                connections.inc();
                made += 1;
                notices.connection.store(made, Ordering::Relaxed);
                // Whatever was sent while nothing listened.
                notices.tokens.notify_one();
                notices.key.notify_one();
                loop {
                    tokio::select! {
                        payload = payloads.recv() => match payload.as_deref() {
                            Some("tokens") => notices.tokens.notify_one(),
                            Some("key") => notices.key.notify_one(),
                            Some(_) => {}
                            None => break,
                        },
                        () = sleep(ping) => {
                            let answered = timeout(STEP_LIMIT, session.batch_execute("")).await;
                            if !matches!(answered, Ok(Ok(()))) {
                                break;
                            }
                        }
                    }
                }
                notices.connection.store(0, Ordering::Relaxed);
                tracing::warn!("the connection that listens for notices ended");
            }
            // Said once: the tries come a second apart.
            Err(error) if std::mem::replace(&mut failing, true) => {
                tracing::debug!(error = %error, "still cannot listen for notices");
            }
            Err(error) => {
                tracing::warn!(error = %error, "cannot listen for notices");
            }
        }
        sleep(jittered(wait)).await;
        wait = (wait * 2).min(LAST_RETRY);
    }
}

/// From half of `wait` to all of it, so that replicas which lost the database
/// together do not come back to it together.
fn jittered(wait: Duration) -> Duration {
    let mut random = [0_u8; 2];
    // Where there is none to be had, the whole wait does as well.
    let _ = SystemRandom::new().fill(&mut random);
    let part = f64::from(u16::from_ne_bytes(random)) / f64::from(u16::MAX);
    wait.mul_f64(1.0 - part / 2.0)
}

/// What the last look at the signing key found.
enum Key {
    Usable,
    /// It could not be read, which says nothing about the key.
    Unread(String),
    /// It is there and this replica cannot open it.
    Unusable(String),
}

impl Key {
    fn say(&self) {
        match self {
            Self::Usable => tracing::info!("the signing key is usable again"),
            Self::Unread(error) => {
                tracing::warn!(error = %error, "the signing key could not be read");
            }
            Self::Unusable(error) => {
                tracing::error!(error = %error, "this replica cannot use the signing key");
            }
        }
    }
}

/// The tokens, read with the `store_meta` row in one transaction. An old
/// primary left up answers with the tokens as they were, so while the replica
/// has a lease, `held`, the row has to cover its record, as a pooled read's
/// does.
async fn tokens(
    owner: &Owner,
    held: Option<&Held>,
    client: &mut tokio_postgres::Client,
) -> Result<Vec<TokenRow>, DbError> {
    let tx = client.transaction().await?;
    let found = owner.read_row(&tx).await?;
    let rows = db::tokens::all(&tx).await?;
    tx.commit().await?;
    if let Some(held) = held
        && !found.is_some_and(|found| owner.covers(held, &found.row))
    {
        return Err(DbError::Unreachable(
            "the server that answers lacks the ownership record's last commit".to_owned(),
        ));
    }
    Ok(rows)
}

/// What `read` answers, in its time, over the pass's own connection or, where
/// none can be made, as when Postgres has no slot left, over one of `pool`'s.
/// A connection of its own that answers is left in `session`.
async fn over<T>(
    database: &Database,
    pool: Option<&Pool>,
    session: &mut Option<Session>,
    read: impl AsyncFnOnce(&mut tokio_postgres::Client) -> Result<T, DbError>,
) -> Result<T, DbError> {
    let answered = async {
        let own = match session.take() {
            Some(open) => Some(open),
            None => timeout(OWN_CONNECTION_WAIT, database.reader())
                .await
                .ok()
                .and_then(Result::ok),
        };
        let Some(mut own) = own else {
            let Some(pool) = pool else {
                return Err(DbError::Unreachable(
                    "no connection can be made, and no pooled one is trusted without a record \
                     that moves"
                        .to_owned(),
                ));
            };
            let mut client = pool.get().await?;
            let answer = read(&mut client).await;
            if answer.is_ok() {
                client.answered();
            }
            return answer;
        };
        let answer = read(&mut own).await?;
        *session = Some(own);
        Ok(answer)
    };
    timeout(READ_LIMIT, answered)
        .await
        .unwrap_or_else(|_| Err(DbError::Unreachable("no answer in time".to_owned())))
}

/// What the reading works from.
pub(crate) struct Reload {
    pub(crate) database: Database,
    pub(crate) pool: Pool,
    pub(crate) owner: Arc<Owner>,
    pub(crate) keks: Arc<Keks>,
    pub(crate) kept: Kept,
    pub(crate) tokens: Arc<Tokens>,
    pub(crate) notices: Arc<Notices>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) token_poll: Duration,
    pub(crate) key_poll: Duration,
}

/// Why the tokens were not taken.
#[derive(Debug, thiserror::Error)]
enum Unread {
    #[error("the notes of revoked tokens could not be listed: {0}")]
    Notes(#[from] BucketError),
    #[error(transparent)]
    Table(#[from] DbError),
    /// They were read, and the notes have to be listed again before them.
    #[error("the connection that listens for notices changed under the read")]
    Dropped,
}

/// Says which tokens are refused that the database holds as live, where that
/// has changed since it was last said.
pub(crate) fn say_forgotten(tokens: &Tokens, clock: &dyn Clock, said: &mut Vec<String>) {
    let forgotten = tokens.forgotten(system_time(clock.now_ms()));
    if forgotten != *said && !forgotten.is_empty() {
        tracing::warn!(
            token_count = forgotten.len(),
            "refusing tokens that were revoked and that the database holds as live, as after a \
             restore: {}",
            forgotten.join(", ")
        );
    }
    *said = forgotten;
}

/// Reads the tokens and the key again, on a notice and when the store's clock
/// says to, for as long as it runs. A read that fails stays due.
pub(crate) async fn reload(from: Reload) {
    let tick = TICK.min(from.token_poll).min(from.key_poll);
    // The server read the tokens as it started.
    let mut tokens_read = from.tokens.began();
    let mut key_read = tokens_read;
    let (mut tokens_due, mut key_due) = (false, true);
    // What was last said, so that each change is said once.
    let mut tokens_unread = None;
    let mut key = Key::Usable;
    // What the server said as it started.
    let mut forgotten = from.tokens.forgotten(system_time(from.clock.now_ms()));
    // The connection that listened when the notes were last listed.
    let mut listed = 0;
    loop {
        tokio::select! {
            () = from.notices.tokens.notified() => tokens_due = true,
            () = from.notices.key.notified() => key_due = true,
            () = sleep(tick) => {}
        }
        let now = from.clock.boot_now();
        tokens_due |= now.saturating_sub(tokens_read) >= from.token_poll;
        key_due |= now.saturating_sub(key_read) >= from.key_poll;
        let mut failed = false;
        // Dropped with the pass, which closes it.
        let mut session = None;
        // Taken before the first statement, as a request takes it.
        let held = from.owner.held();
        // A pooled connection may be older than a failover. Only a lease has a
        // record to judge its row by, and a record that stands still may be one
        // that an old primary's row covers. Busy connections outlive the drop
        // of the idle ones, so the pool is not taken from at all then.
        let pool = (held.is_some() && from.owner.record_unchanged() < LEASE).then_some(&from.pool);
        if tokens_due {
            let connection = from.notices.connection();
            let taken = async {
                if connection == 0 || connection != listed {
                    from.tokens.remember(from.kept.revoked_tokens().await?);
                    listed = connection;
                }
                // What the listing took is no age of the rows.
                let began = from.clock.boot_now();
                let read = async |client: &mut tokio_postgres::Client| {
                    tokens(&from.owner, held.as_ref(), client).await
                };
                let rows = over(&from.database, pool, &mut session, read).await?;
                Ok::<_, Unread>((rows, began))
            };
            let taken = taken.await.and_then(|read| {
                let same = from.notices.connection() == connection;
                same.then_some(read).ok_or(Unread::Dropped)
            });
            match taken {
                Ok((rows, began)) => {
                    from.tokens.replace(rows, began);
                    (tokens_read, tokens_due) = (now, false);
                    if tokens_unread.take().is_some() {
                        tracing::info!("the tokens are read again");
                    }
                    say_forgotten(&from.tokens, &*from.clock, &mut forgotten);
                }
                Err(error) => {
                    failed = matches!(error, Unread::Table(_));
                    // Once for each kind of reason, so that the log never
                    // names one that has passed while calls are refused.
                    let why = std::mem::discriminant(&error);
                    if tokens_unread.replace(why) != Some(why) {
                        tracing::warn!(error = %error, "the tokens could not be read again");
                    }
                }
            }
        }
        // After a failure the tokens are tried again first, not behind the key.
        if key_due && !failed {
            let read =
                async |client: &mut tokio_postgres::Client| db::keys::current(&*client).await;
            let found = match over(&from.database, pool, &mut session, read).await {
                Err(error) => Key::Unread(error.to_string()),
                Ok(current) => {
                    (key_read, key_due) = (now, false);
                    match current {
                        None => Key::Unusable("the database holds no signing key".to_owned()),
                        Some(current) => from
                            .keks
                            .open(&current.key_id, &current.sealed)
                            .map_or_else(|error| Key::Unusable(error.to_string()), |_| Key::Usable),
                    }
                }
            };
            // One that could not be read says nothing about the key.
            if !matches!(found, Key::Unread(_)) {
                let unusable = matches!(found, Key::Unusable(_));
                from.notices.key_unusable.store(unusable, Ordering::Relaxed);
            }
            if std::mem::discriminant(&found) != std::mem::discriminant(&key) {
                found.say();
                key = found;
            }
        }
    }
}
