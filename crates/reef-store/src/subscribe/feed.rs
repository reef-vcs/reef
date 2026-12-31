//! The replica's `LISTEN` connection and what it has the replica read again:
//! the tokens and the signing key. Each is also read on a timer, so a notice
//! that is lost only delays it. The reading has a connection of its own where
//! one can be made, which requests cannot take, and a pooled one where not.
//! How long a revoked token can work does not rest on either: a replica whose
//! last good read is old refuses every call.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

use crate::auth::{READ_LIMIT, Tokens};
use crate::clock::Clock;
use crate::db::{self, Database, DbError, Pool, Session};
use crate::keys::Keks;
use crate::owner::STEP_LIMIT;

/// The channel every notice is sent on.
const CHANNEL: &str = "reef_store";
/// Between two tries at the `LISTEN` connection, doubling.
const FIRST_RETRY: Duration = Duration::from_millis(100);
const LAST_RETRY: Duration = Duration::from_secs(30);
/// How often the reading looks at the clock, which is also how soon it tries
/// again after a read that failed.
const TICK: Duration = Duration::from_secs(1);
/// How long the reading waits for a connection of its own before it takes a
/// pooled one.
const OWN_CONNECTION_WAIT: Duration = Duration::from_secs(2);

/// What has to be read again. A notice already waiting covers the next one.
#[derive(Default)]
pub(crate) struct Notices {
    tokens: Notify,
    key: Notify,
}

/// Listens for notices for as long as it runs. `ping` is how often an idle
/// connection is asked whether it still answers.
pub(crate) async fn listen(database: Database, notices: Arc<Notices>, ping: Duration) {
    let mut wait = FIRST_RETRY;
    loop {
        match database.listen(CHANNEL).await {
            Ok((session, mut payloads)) => {
                wait = FIRST_RETRY;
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
                tracing::warn!("the connection that listens for notices ended");
            }
            Err(error) => {
                tracing::warn!(error = %error, "cannot listen for notices");
            }
        }
        sleep(wait).await;
        wait = (wait * 2).min(LAST_RETRY);
    }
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

/// What `read` answers, in its time, over the reading's own connection or,
/// where none can be made, as when Postgres has no slot left, over a pooled
/// one. A connection of its own that answers is kept for the next read.
async fn over<T>(
    database: &Database,
    pool: &Pool,
    session: &mut Option<Session>,
    read: impl AsyncFnOnce(&tokio_postgres::Client) -> Result<T, DbError>,
) -> Result<T, DbError> {
    let late = || DbError::Unreachable("no answer in time".to_owned());
    let own = match session.take() {
        Some(open) => Some(open),
        None => timeout(OWN_CONNECTION_WAIT, database.reader())
            .await
            .ok()
            .and_then(Result::ok),
    };
    let Some(own) = own else {
        return timeout(READ_LIMIT, pool.read(read))
            .await
            .unwrap_or_else(|_| Err(late()));
    };
    let answer = timeout(READ_LIMIT, read(&own))
        .await
        .unwrap_or_else(|_| Err(late()))?;
    *session = Some(own);
    Ok(answer)
}

/// What the reading works from.
pub(crate) struct Reload {
    pub(crate) database: Database,
    pub(crate) pool: Pool,
    pub(crate) keks: Arc<Keks>,
    pub(crate) tokens: Arc<Tokens>,
    pub(crate) notices: Arc<Notices>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) token_poll: Duration,
    pub(crate) key_poll: Duration,
}

/// Reads the tokens and the key again, on a notice and when the store's clock
/// says to, for as long as it runs. A read that fails stays due.
pub(crate) async fn reload(from: Reload) {
    let tick = TICK.min(from.token_poll).min(from.key_poll);
    let mut session = None;
    // The server read the tokens as it started.
    let mut tokens_read = from.tokens.began();
    let mut key_read = tokens_read;
    let (mut tokens_due, mut key_due) = (false, true);
    // What was last said, so that each change is said once.
    let mut tokens_unread = false;
    let mut key = Key::Usable;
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
        if tokens_due {
            let read = async |client: &tokio_postgres::Client| db::tokens::all(client).await;
            match over(&from.database, &from.pool, &mut session, read).await {
                Ok(rows) => {
                    from.tokens.replace(rows, now);
                    (tokens_read, tokens_due) = (now, false);
                    if std::mem::take(&mut tokens_unread) {
                        tracing::info!("the tokens are read again");
                    }
                }
                Err(error) => {
                    failed = true;
                    if !std::mem::replace(&mut tokens_unread, true) {
                        tracing::warn!(error = %error, "the tokens could not be read again");
                    }
                }
            }
        }
        // After a failure the tokens are tried again first, not behind the key.
        if key_due && !failed {
            let read = async |client: &tokio_postgres::Client| db::keys::current(client).await;
            let found = match over(&from.database, &from.pool, &mut session, read).await {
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
            if std::mem::discriminant(&found) != std::mem::discriminant(&key) {
                found.say();
                key = found;
            }
        }
    }
}
