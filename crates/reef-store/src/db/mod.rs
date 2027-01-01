//! Postgres (ADR 0129 decisions 3 and 4): how the store connects, and the
//! queries. Every transaction is READ COMMITTED, the server's default.

pub(crate) mod keys;
pub(crate) mod ledger;
pub(crate) mod meta;
pub(crate) mod migrate;
pub(crate) mod objects;
mod pgtls;
pub(crate) mod repos;
pub(crate) mod tls;
pub(crate) mod tokens;
pub(crate) mod usage;

use std::future::poll_fn;
use std::ops::{Deref, DerefMut};
use std::str::FromStr as _;
use std::time::Duration;

use deadpool_postgres::{Manager, ManagerConfig, Object, RecyclingMethod, Runtime};
use reef_error::{Classify, ErrorKind};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_postgres::config::{ChannelBinding, Host, SslMode, TargetSessionAttrs};
use tokio_postgres::error::SqlState;
use tokio_postgres::{AsyncMessage, Connection, GenericClient, NoTls, Transaction};

use crate::config::{DatabaseConfig, DatabaseTls};
use crate::owner::STEP_LIMIT;
use crate::secrets::{client_tls, read_secret};

/// What every pooled connection sets.
pub(crate) const POOL_SETTINGS: &str = "-c statement_timeout=10s -c lock_timeout=2s \
     -c idle_in_transaction_session_timeout=30s -c synchronous_commit=on";
/// How long making a connection may take: TCP, TLS and Postgres's startup
/// exchange.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a request waits for a pooled connection to come free (ADR 0129
/// decision 13).
pub(crate) const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(2);

/// Why the database could not do what was asked.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DbError {
    /// A file or setting the connection is made from cannot be used.
    #[error("database: {0}")]
    Setup(String),
    /// As many writes as may wait on the database at once already do.
    #[error("the database has not answered the writes that already wait for it")]
    Busy,
    /// No connection could be made.
    #[error("the database could not be reached: {0}")]
    Unreachable(String),
    /// The server that answered takes no writes.
    #[error(
        "the database is read-only, as a standby is, or one with default_transaction_read_only \
         on: reef-store connects only to a server that accepts writes"
    )]
    ReadOnly,
    /// A statement failed.
    #[error("a database request failed: {message}")]
    Query {
        /// The server's message, or why there was no answer.
        message: String,
        /// The server's error code, when it answered with one.
        code: Option<SqlState>,
    },
    /// A row holds what this build cannot read.
    #[error("the database holds what this reef-store cannot read: {0}")]
    Corrupt(String),
}

impl DbError {
    /// Whether the same request is likely to succeed at once: it lost a lock
    /// wait, a deadlock or a serialization failure.
    pub(crate) fn is_contention(&self) -> bool {
        matches!(self, Self::Query { code: Some(code), .. } if [
            SqlState::LOCK_NOT_AVAILABLE,
            SqlState::T_R_DEADLOCK_DETECTED,
            SqlState::T_R_SERIALIZATION_FAILURE,
        ]
        .contains(code))
    }

    pub(crate) fn has_code(&self, wanted: &SqlState) -> bool {
        matches!(self, Self::Query { code: Some(code), .. } if code == wanted)
    }
}

impl Classify for DbError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Setup(_) => ErrorKind::InvalidArgument,
            Self::Busy | Self::Unreachable(_) | Self::ReadOnly | Self::Query { .. } => {
                ErrorKind::Unavailable
            }
            Self::Corrupt(_) => ErrorKind::Internal,
        }
    }
}

impl From<tokio_postgres::Error> for DbError {
    fn from(error: tokio_postgres::Error) -> Self {
        // What `target_session_attrs` refuses carries a permission error that
        // no system call gave.
        let refused = std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<std::io::Error>())
            .is_some_and(|io| {
                io.kind() == std::io::ErrorKind::PermissionDenied && io.raw_os_error().is_none()
            });
        if refused {
            return Self::ReadOnly;
        }
        // The error's own text is only "db error"; the server's is in it.
        let message = error.as_db_error().map_or_else(
            || match std::error::Error::source(&error) {
                Some(source) => format!("{error}: {source}"),
                None => error.to_string(),
            },
            |db| db.message().to_owned(),
        );
        Self::Query {
            message,
            code: error.code().cloned(),
        }
    }
}

impl From<deadpool_postgres::PoolError> for DbError {
    fn from(error: deadpool_postgres::PoolError) -> Self {
        match error {
            deadpool_postgres::PoolError::Backend(error) => Self::from(error),
            other => Self::Unreachable(other.to_string()),
        }
    }
}

/// Commits `tx`, with no `statement_timeout`.
///
/// A commit that waits on a synchronous standby has already happened here,
/// and a cancelled wait is answered with success: the store would answer for a
/// write the standby does not hold. Postgres does not arm `statement_timeout`
/// while it waits (seen on Postgres 19), but its documentation promises no such
/// order, so the timeout is set to 0 all the same. A cancel request or
/// `pg_cancel_backend` does end the wait: the store sends neither, and an
/// operator must not. Emptying `synchronous_standby_names` ends it too (ADR
/// 0129's amendment of 2026-12-29).
///
/// So this may not return. A caller that stops waiting, or whose connection
/// is lost, has no answer: the outcome is unknown, not "failed". The commit
/// may be durable here and reach the standby later. Whatever retries has to
/// find what it committed, as `CreateRepository` does by name and the
/// heartbeat does by the row being ahead of the record.
pub(crate) async fn commit(tx: Transaction<'_>) -> Result<(), DbError> {
    tx.batch_execute("SET LOCAL statement_timeout = 0").await?;
    Ok(tx.commit().await?)
}

/// Whether the database has the table `init` writes its store in.
pub(crate) async fn has_store(client: &impl GenericClient) -> Result<bool, DbError> {
    let found = client
        .query_one("SELECT to_regclass('store_meta') IS NOT NULL", &[])
        .await?;
    Ok(found.get(0))
}

/// Where the database is and how to reach it.
#[derive(Clone)]
pub(crate) struct Database {
    connect: tokio_postgres::Config,
    /// `None` for plaintext.
    tls: Option<pgtls::Tls>,
}

impl Database {
    /// From a validated `[database]`.
    pub(crate) fn new(config: &DatabaseConfig) -> Result<Self, DbError> {
        let mut connect = tokio_postgres::Config::from_str(&config.url)
            .map_err(|error| DbError::Setup(format!("database.url: {error}")))?;
        if let Some(path) = &config.password_file {
            let password = read_secret(path)
                .map_err(|error| DbError::Setup(format!("database.password_file: {error}")))?;
            connect.password(password.as_bytes());
        }
        // Postgres offers no TLS on a Unix socket, and `libpq` asks for none.
        let sockets = !connect.get_hosts().is_empty()
            && connect.get_hostaddrs().is_empty()
            && connect
                .get_hosts()
                .iter()
                .all(|host| !matches!(host, Host::Tcp(_)));
        let tls = match config.tls {
            DatabaseTls::Require if !sockets => Some(pgtls::Tls::new(
                client_tls(config.ca_file.as_deref())
                    .map_err(|error| DbError::Setup(format!("database.ca_file: {error}")))?,
            )),
            DatabaseTls::Require | DatabaseTls::Disable => None,
        };
        // What the file says, whatever `sslmode` the URL carries.
        connect
            .ssl_mode(if tls.is_some() {
                SslMode::Require
            } else {
                SslMode::Disable
            })
            .channel_binding(ChannelBinding::Disable)
            .application_name("reef-store")
            // A hot standby shows a commit only once it has replayed it, and
            // the fence takes a commit it was told of to be visible.
            .target_session_attrs(TargetSessionAttrs::ReadWrite)
            .connect_timeout(CONNECT_TIMEOUT)
            // A dead peer is found in seconds, whether the connection is idle
            // or holds data the peer never acknowledged.
            .keepalives(true)
            .keepalives_idle(Duration::from_secs(5))
            .keepalives_interval(Duration::from_secs(5))
            .keepalives_retries(3)
            .tcp_user_timeout(Duration::from_secs(20));
        Ok(Self { connect, tls })
    }

    /// `host:port/dbname`, the database's default name in the ownership
    /// record.
    pub(crate) fn address(&self) -> String {
        let host = match self.connect.get_hosts().first() {
            Some(Host::Tcp(name)) => name.clone(),
            #[cfg(unix)]
            Some(Host::Unix(path)) => path.display().to_string(),
            None => self
                .connect
                .get_hostaddrs()
                .first()
                .map(ToString::to_string)
                .unwrap_or_default(),
        };
        let port = self.connect.get_ports().first().copied().unwrap_or(5432);
        // Postgres names the database after the user when the URL names none.
        let name = self
            .connect
            .get_dbname()
            .or_else(|| self.connect.get_user())
            .unwrap_or_default();
        format!("{host}:{port}/{name}")
    }

    /// The settings with `options` added to what the URL gives.
    fn with_options(&self, options: &str) -> tokio_postgres::Config {
        let mut config = self.connect.clone();
        let given = config.get_options().unwrap_or_default();
        // No command's output carries a notice.
        config.options(format!("{given} -c client_min_messages=warning {options}").trim());
        config
    }

    /// The pool of request connections, at most `max` of them.
    pub(crate) fn pool(&self, max: usize) -> Result<Pool, DbError> {
        let config = self.with_options(POOL_SETTINGS);
        let manager_config = ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        };
        let manager = match &self.tls {
            Some(tls) => Manager::from_config(config, tls.clone(), manager_config),
            None => Manager::from_config(config, NoTls, manager_config),
        };
        deadpool_postgres::Pool::builder(manager)
            .max_size(max)
            .wait_timeout(Some(ACQUIRE_TIMEOUT))
            .create_timeout(Some(CONNECT_TIMEOUT))
            .runtime(Runtime::Tokio1)
            .build()
            .map(Pool)
            .map_err(|error| DbError::Setup(error.to_string()))
    }

    /// A connection of its own, outside the pool, with `options` set: for
    /// migrations and for the session lock. Only making it is bounded here;
    /// what is sent on it may wait as long as `options` let it.
    pub(crate) async fn session(&self, options: &str) -> Result<Session, DbError> {
        self.connect_session(self.with_options(options), None).await
    }

    /// A session for reading the tokens and the signing key, under a name of
    /// its own so that `pg_stat_activity` tells it from the pool's.
    pub(crate) async fn reader(&self) -> Result<Session, DbError> {
        let mut config = self.with_options(POOL_SETTINGS);
        config.application_name("reef-store-tokens");
        self.connect_session(config, None).await
    }

    /// A session that listens on `channel`, and each payload sent to it. The
    /// receiver ends with the connection. A payload that finds the receiver
    /// full is dropped.
    pub(crate) async fn listen(
        &self,
        channel: &str,
    ) -> Result<(Session, mpsc::Receiver<String>), DbError> {
        let (sender, receiver) = mpsc::channel(16);
        let session = self
            .connect_session(self.with_options(POOL_SETTINGS), Some(sender))
            .await?;
        // A server that has stopped answering enforces no timeout of its own.
        timeout(
            STEP_LIMIT,
            session.batch_execute(&format!("LISTEN {channel}")),
        )
        .await
        .map_err(|_| DbError::Unreachable("no answer in time".to_owned()))??;
        Ok((session, receiver))
    }

    async fn connect_session(
        &self,
        config: tokio_postgres::Config,
        notices: Option<mpsc::Sender<String>>,
    ) -> Result<Session, DbError> {
        let unreachable = |error: tokio_postgres::Error| match DbError::from(error) {
            DbError::ReadOnly => DbError::ReadOnly,
            other => DbError::Unreachable(other.to_string()),
        };
        let connect = async {
            let (client, connection) = if let Some(tls) = &self.tls {
                let (client, connection) =
                    config.connect(tls.clone()).await.map_err(unreachable)?;
                (client, tokio::spawn(drive(connection, notices)))
            } else {
                let (client, connection) = config.connect(NoTls).await.map_err(unreachable)?;
                (client, tokio::spawn(drive(connection, notices)))
            };
            Ok(Session { client, connection })
        };
        // `connect_timeout` ends with the TCP handshake.
        timeout(CONNECT_TIMEOUT, connect).await.unwrap_or_else(|_| {
            Err(DbError::Unreachable(
                "no answer while connecting".to_owned(),
            ))
        })
    }
}

/// Runs a session's connection until it ends, handing on what it is notified of.
async fn drive<S, T>(mut connection: Connection<S, T>, notices: Option<mpsc::Sender<String>>)
where
    S: AsyncRead + AsyncWrite + Unpin,
    T: AsyncRead + AsyncWrite + Unpin,
{
    while let Some(Ok(message)) = poll_fn(|cx| connection.poll_message(cx)).await {
        if let (AsyncMessage::Notification(notice), Some(notices)) = (message, &notices) {
            let _ = notices.try_send(notice.payload().to_owned());
        }
    }
}

/// The pool's connections.
pub(crate) struct PoolCounts {
    pub(crate) in_use: usize,
    pub(crate) idle: usize,
    pub(crate) waiting: usize,
}

/// The pool of request connections.
#[derive(Clone)]
pub(crate) struct Pool(deadpool_postgres::Pool);

impl Pool {
    /// A connection, which goes back only through [`Pooled::answered`].
    pub(crate) async fn get(&self) -> Result<Pooled, DbError> {
        Ok(Pooled(Some(self.0.get().await?)))
    }

    /// Its connections now, and who waits for one.
    pub(crate) fn counts(&self) -> PoolCounts {
        let status = self.0.status();
        PoolCounts {
            in_use: status.size.saturating_sub(status.available),
            idle: status.available,
            waiting: status.waiting,
        }
    }

    /// Closes the pool: idle connections now, the others as they come back.
    pub(crate) fn close(&self) {
        self.0.close();
    }

    /// Closes every connection that waits in the pool.
    pub(crate) fn drop_idle(&self) {
        drop(self.0.retain(|_, _| false));
    }

    /// One read on a pooled connection, within [`STEP_LIMIT`]. The connection
    /// goes back once the read is answered, and is closed otherwise.
    pub(crate) async fn read<T>(
        &self,
        read: impl AsyncFnOnce(&tokio_postgres::Client) -> Result<T, DbError>,
    ) -> Result<T, DbError> {
        self.in_time(async {
            let client = self.get().await?;
            let answer = read(&client).await;
            client.answered();
            answer
        })
        .await
    }

    /// [`Self::read`], for a read that may stop before its answer ends, and
    /// says beside what it read whether it got there. Where it did not, or
    /// failed, the connection is closed: with rows still on their way the next
    /// caller's query would wait behind them, and closing it also ends this
    /// one's. [`STEP_LIMIT`] starts once there is a connection, so that a read
    /// that Postgres ends sooner is ended by Postgres.
    pub(crate) async fn read_part<T>(
        &self,
        read: impl AsyncFnOnce(&tokio_postgres::Client) -> Result<(T, bool), DbError>,
    ) -> Result<T, DbError> {
        let client = self.get().await?;
        self.in_time(async move {
            let answer = read(&client).await;
            if matches!(answer, Ok((_, true))) {
                client.answered();
            }
            answer.map(|(answer, _)| answer)
        })
        .await
    }

    /// What `work` answers, or an error after [`STEP_LIMIT`]: a server that
    /// has stopped answering enforces no timeout of its own, and a commit has
    /// none. A [`Pooled`] that `work` holds is closed with it, as the idle
    /// connections are. A write's stays with its task.
    pub(crate) async fn in_time<T>(
        &self,
        work: impl Future<Output = Result<T, DbError>>,
    ) -> Result<T, DbError> {
        if let Ok(done) = timeout(STEP_LIMIT, work).await {
            return done;
        }
        self.drop_idle();
        Err(DbError::Unreachable("no answer in time".to_owned()))
    }
}

/// A pooled connection in use. Dropped without [`Pooled::answered`], as when
/// its caller stops waiting, it is closed: a request still unanswered on it
/// would be ahead of the next caller's.
pub(crate) struct Pooled(Option<Object>);

impl Pooled {
    /// Every request its caller waited for was answered, with a result or an
    /// error, so it goes back to the pool. A transaction dropped unfinished
    /// has queued a `ROLLBACK` that nothing waits for, which the server runs
    /// before the next request.
    pub(crate) fn answered(mut self) {
        drop(self.0.take());
    }
}

impl Deref for Pooled {
    type Target = tokio_postgres::Client;

    fn deref(&self) -> &Self::Target {
        match &self.0 {
            Some(connection) => connection,
            None => unreachable!("only `answered` and `drop` take the connection"),
        }
    }
}

impl DerefMut for Pooled {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match &mut self.0 {
            Some(connection) => connection,
            None => unreachable!("only `answered` and `drop` take the connection"),
        }
    }
}

impl Drop for Pooled {
    fn drop(&mut self) {
        if let Some(connection) = self.0.take() {
            // Out of the pool, dropping it closes it.
            drop(Object::take(connection));
        }
    }
}

/// A connection of its own. Dropping it closes the connection, and so gives up
/// every session lock it holds.
pub(crate) struct Session {
    client: tokio_postgres::Client,
    connection: JoinHandle<()>,
}

impl Deref for Session {
    type Target = tokio_postgres::Client;

    fn deref(&self) -> &Self::Target {
        &self.client
    }
}

impl DerefMut for Session {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.client
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // A statement may be stuck on the connection, which would keep the
        // task, and the session lock, alive.
        self.connection.abort();
    }
}
