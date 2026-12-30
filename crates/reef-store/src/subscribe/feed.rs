//! The replica's `LISTEN` connection and what it has the replica read again:
//! the tokens and the signing key. Each is also read on a timer, over the
//! pool, so a notice that is lost, or a connection that cannot be made, only
//! delays it.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};

use crate::auth::Tokens;
use crate::db::tokens::TokenRow;
use crate::db::{self, Database, DbError, Pool};
use crate::owner::STEP_LIMIT;
use crate::store::Replica;

/// The channel every notice is sent on.
const CHANNEL: &str = "reef_store";
/// Between two tries at the `LISTEN` connection, doubling.
const FIRST_RETRY: Duration = Duration::from_millis(100);
const LAST_RETRY: Duration = Duration::from_secs(30);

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

/// Every token, as the database holds them now.
pub(crate) async fn read_tokens(pool: &Pool) -> Result<Vec<TokenRow>, DbError> {
    pool.in_time(async {
        let client = pool.get().await?;
        let found = db::tokens::all(&*client).await;
        client.answered();
        found
    })
    .await
}

/// Whether this replica's KEKs open the current signing key, and why not.
async fn check_key(replica: &Replica) -> Result<(), String> {
    let found = replica.pool.in_time(async {
        let client = replica.pool.get().await?;
        let found = db::keys::current(&*client).await;
        client.answered();
        found
    });
    let key = found
        .await
        .map_err(|error| error.to_string())?
        .ok_or("the database holds no signing key")?;
    replica
        .keks
        .open(&key.key_id, &key.sealed)
        .map(drop)
        .map_err(|error| error.to_string())
}

/// Reads the tokens and the key again, on a notice and on a timer, for as
/// long as it runs.
pub(crate) async fn reload(
    replica: Arc<Replica>,
    tokens: Arc<Tokens>,
    notices: Arc<Notices>,
    token_poll: Duration,
    key_poll: Duration,
) {
    let mut every_token_poll = interval(token_poll);
    let mut every_key_poll = interval(key_poll);
    every_token_poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
    every_key_poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // What was last said of the key, so that a change is said once.
    let mut key_refused = None;
    loop {
        let (read_the_tokens, look_at_the_key) = tokio::select! {
            () = notices.tokens.notified() => (true, false),
            _ = every_token_poll.tick() => (true, false),
            () = notices.key.notified() => (false, true),
            _ = every_key_poll.tick() => (false, true),
        };
        if read_the_tokens {
            match read_tokens(&replica.pool).await {
                Ok(rows) => tokens.replace(rows),
                Err(error) => {
                    tracing::warn!(error = %error, "the tokens could not be read again");
                }
            }
        }
        if look_at_the_key {
            let refused = check_key(&replica).await.err();
            if refused != key_refused {
                if let Some(error) = &refused {
                    tracing::error!(error = %error, "this replica cannot use the signing key");
                }
                key_refused = refused;
            }
        }
    }
}
