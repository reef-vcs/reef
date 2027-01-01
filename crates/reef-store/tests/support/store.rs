//! One test's store: a database and a role of its own, a bucket prefix of its
//! own, and a fresh KEK. The database is dropped with it.

use std::path::PathBuf;
use std::str::FromStr as _;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use prometheus_client::registry::Registry;
use reef_api::store::auth::{Caller, Scope};
use reef_api::store::v1;
use reef_objects::ObjectId;
use reef_store::Store;
use reef_store::bucket::fault::FaultBucket;
use reef_store::bucket::{Bucket, BucketMetrics, Client, Condition, Key, S3Bucket};
use reef_store::clock::{Clock, SystemClock};
use reef_store::config::{Config, DatabaseTls};
use reef_store::testing::Knobs;
use ring::rand::SecureRandom as _;
use tokio::time::{Instant, sleep};
use tokio_postgres::NoTls;
use tokio_postgres::config::Host;

use super::TestServices;
use super::proxy::{Proxy, Upstream};

/// No loops: a test beats and polls by hand.
pub(crate) const BY_HAND: Knobs = Knobs {
    beat: Duration::from_secs(10),
    retry: Duration::from_secs(1),
    poll: Duration::from_secs(5),
    background: false,
    turn_limit: Duration::from_secs(20),
    poll_limit: Duration::from_secs(10),
    statement_limit: Duration::from_secs(7),
};

fn random_hex() -> String {
    let mut random = [0_u8; 8];
    ring::rand::SystemRandom::new().fill(&mut random).unwrap();
    format!("{:016x}", u64::from_be_bytes(random))
}

/// An administrator's token, which `CreateRepository` needs.
pub(crate) fn caller() -> Caller {
    Caller {
        token_id: "00000000000000a1".to_owned(),
        identity_id: None,
        scope: Scope::Admin,
    }
}

/// [`caller`], where a request's future borrows it.
pub(crate) static CALLER: LazyLock<Caller> = LazyLock::new(caller);

pub(crate) fn create_request(name: &str) -> v1::CreateRepositoryRequest {
    v1::CreateRepositoryRequest {
        name: name.to_owned(),
        object_format: 1,
        default_bookmark: "main".to_owned(),
    }
}

/// The `cause` of an `UNAVAILABLE` status.
pub(crate) fn cause(status: &tonic::Status) -> String {
    assert_eq!(status.code(), tonic::Code::Unavailable, "{status:?}");
    reef_api::error::detail(status)
        .expect("a detail")
        .metadata
        .get("cause")
        .cloned()
        .unwrap_or_default()
}

/// Writes operations `from` to `through` into the database, unkeyed, as writes
/// whose ledger PUTs never ran.
pub(crate) async fn add_operations(
    sql: &tokio_postgres::Client,
    repo_id: i64,
    from: i64,
    through: i64,
    history: &str,
) {
    for sequence in from..=through {
        sql.execute(
            "INSERT INTO operations (repo_id, sequence, id, kind, recorded_at, body)
             VALUES ($1, $2, encode(sha256(convert_to($3, 'UTF8')), 'hex'), 2, clock_timestamp(), '')",
            &[&repo_id, &sequence, &format!("{history} {sequence}")],
        )
        .await
        .unwrap();
    }
    sql.execute(
        "UPDATE log_heads SET head_sequence = $2,
             chain = (SELECT decode(id, 'hex') FROM operations
                      WHERE repo_id = $1 AND sequence = $2)
         WHERE repo_id = $1",
        &[&repo_id, &through],
    )
    .await
    .unwrap();
}

pub(crate) struct TestStore {
    pub(crate) config: Config,
    /// The S3 server, without faults.
    pub(crate) s3: Arc<S3Bucket>,
    server: tokio_postgres::Config,
    database: String,
    role: String,
    /// The role the configuration logs in as: `role`, unless a test gives the
    /// store one of its own to log in through.
    login: String,
    /// Holds the password, the KEK, the bucket's credential files and the
    /// configuration file.
    dir: tempfile::TempDir,
    /// Whether the database outlives this, for a server that is removed anyway.
    keep_database: bool,
}

impl TestStore {
    /// A database, a role and a configuration, before `init`.
    pub(crate) async fn new(services: &TestServices) -> Self {
        let server = tokio_postgres::Config::from_str(&services.database_url).unwrap();
        let name = format!("reef_store_t_{}", random_hex());
        let password = random_hex();
        let admin = connect(&server).await;
        admin
            .batch_execute(&format!(
                "CREATE ROLE {name} LOGIN NOSUPERUSER NOCREATEDB NOREPLICATION \
                 PASSWORD '{password}'"
            ))
            .await
            .unwrap();
        admin
            .batch_execute(&format!("CREATE DATABASE {name} OWNER {name}"))
            .await
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let password_file = dir.path().join("password");
        std::fs::write(&password_file, &password).unwrap();
        let mut config = Config {
            bucket: services.bucket_config(dir.path()),
            ..Config::default()
        };
        config.bucket.prefix = format!("t/{}/", random_hex());
        config.database.url = url(&server, &name, &name);
        config.database.password_file = Some(password_file);
        config.database.tls = DatabaseTls::Disable;
        config.database.max_connections = 8;
        config.signing.kek_files = vec![dir.path().join("kek")];
        "127.0.0.1:0".clone_into(&mut config.listen.address);
        config.ops.address = "127.0.0.1:0".parse().unwrap();
        config.shutdown.drain = Duration::from_millis(100);
        config.shutdown.grace = Duration::from_secs(5);
        let s3 = Arc::new(S3Bucket::new(&config.bucket).unwrap());
        Self {
            config,
            s3,
            server,
            database: name.clone(),
            role: name.clone(),
            login: name,
            dir,
            keep_database: false,
        }
    }

    /// Leaves the database and its role behind, on a server that is removed with its test.
    pub(crate) fn leave_database(&mut self) {
        self.keep_database = true;
    }

    /// The configuration as a file, for the binary.
    pub(crate) fn config_file(&self) -> PathBuf {
        let path = self.dir.path().join("config.toml");
        std::fs::write(&path, toml::to_string(&self.config).unwrap()).unwrap();
        path
    }

    /// Has the store log in through a role of its own, which switches to the
    /// role that owns its database as each session starts.
    pub(crate) async fn log_in_through_a_member(&mut self) {
        let login = format!("{}_login", self.role);
        let password = std::fs::read_to_string(self.dir.path().join("password")).unwrap();
        let admin = self.admin().await;
        admin
            .batch_execute(&format!(
                "CREATE ROLE {login} LOGIN NOSUPERUSER PASSWORD '{password}' IN ROLE {role};
                 ALTER ROLE {login} SET role = {role}",
                role = self.role
            ))
            .await
            .unwrap();
        self.config.database.url = url(&self.server, &login, &self.database);
        self.login = login;
    }

    /// A session as the role that owns the store's database.
    pub(crate) async fn as_the_store(&self) -> tokio_postgres::Client {
        let mut server = self.server.clone();
        let password = std::fs::read_to_string(self.dir.path().join("password")).unwrap();
        server
            .user(&self.role)
            .password(password)
            .dbname(&self.database);
        connect(&server).await
    }

    /// A store after `init`.
    pub(crate) async fn start(services: &TestServices) -> Self {
        let store = Self::new(services).await;
        store.init().await;
        store
    }

    pub(crate) async fn init(&self) {
        reef_store::init(&self.config, self.s3.clone(), &SystemClock, true)
            .await
            .unwrap();
    }

    /// The S3 server behind faults a test plans.
    pub(crate) fn faults(&self) -> Arc<FaultBucket> {
        Arc::new(FaultBucket::new(self.s3.clone()))
    }

    /// A replica that runs no loop, with `bucket` and `clock`.
    pub(crate) async fn replica_with(
        &self,
        bucket: Arc<dyn Bucket>,
        clock: Arc<dyn Clock>,
    ) -> Store {
        Store::open_with(&self.config, bucket, clock, BY_HAND)
            .await
            .unwrap()
    }

    pub(crate) async fn replica(&self) -> Store {
        self.replica_with(self.s3.clone(), Arc::new(SystemClock))
            .await
    }

    /// A replica that has beaten once, so it is owner-valid.
    pub(crate) async fn owner(&self) -> Store {
        let owner = self.replica().await;
        assert_eq!(owner.hooks().beat().await, "advanced");
        assert!(owner.hooks().is_owner_valid());
        owner
    }

    /// A session on the store's database, as the server's superuser.
    pub(crate) async fn sql(&self) -> tokio_postgres::Client {
        let mut server = self.server.clone();
        server.dbname(&self.database);
        connect(&server).await
    }

    /// A session on the server's own database, as its superuser.
    pub(crate) async fn admin(&self) -> tokio_postgres::Client {
        connect(&self.server).await
    }

    /// The name of the store's database and of its role.
    pub(crate) fn name(&self) -> &str {
        &self.database
    }

    /// The configuration of this store over another database of the same
    /// server.
    pub(crate) fn over_database(&self, database: &str) -> Config {
        let mut config = self.config.clone();
        config.database.url = url(&self.server, &self.login, database);
        config
    }

    /// A peer in front of the store's Postgres. A replica behind it keeps the
    /// store's identity only when `ownership.instance` names it, since the
    /// database's address is the default.
    pub(crate) async fn proxy(&self, tls: Option<tokio_rustls::TlsAcceptor>) -> Proxy {
        let port = self.server.get_ports().first().copied().unwrap_or(5432);
        let upstream = match &self.server.get_hosts()[0] {
            Host::Tcp(name) => Upstream::Tcp(name.clone(), port),
            #[cfg(unix)]
            Host::Unix(dir) => Upstream::Unix(dir.join(format!(".s.PGSQL.{port}"))),
        };
        Proxy::start(upstream, tls).await
    }

    /// The configuration of this store through `proxy`.
    pub(crate) fn through(&self, proxy: &Proxy) -> Config {
        let mut config = self.config.clone();
        config.database.url = format!(
            "host=localhost hostaddr=127.0.0.1 port={} user={} dbname={}",
            proxy.port, self.login, self.database
        );
        config
    }

    /// The object at `name` under the store's prefix.
    /// Replaces a byte of the object `id` of `repository` in its segment, so
    /// that it no longer reads as `id`.
    pub(crate) async fn corrupt(&self, repository: &str, id: ObjectId) {
        let row = self
            .sql()
            .await
            .query_one(
                "SELECT encode(segment_id, 'hex'), segment_offset FROM objects
                 WHERE object_id = $1 AND lpad(to_hex(repo_id), 16, '0') = $2",
                &[&id.as_bytes().as_slice(), &repository],
            )
            .await
            .unwrap();
        let (segment, offset): (String, i32) = (row.get(0), row.get(1));
        let name = format!("r/{repository}/s/{segment}");
        let mut bytes = self.object(&name).await.unwrap();
        bytes[usize::try_from(offset).unwrap()] ^= 0xff;
        let key = self.key(&name);
        self.client()
            .put(&key, bytes.into(), Condition::None)
            .await
            .unwrap();
    }

    pub(crate) async fn object(&self, name: &str) -> Option<Vec<u8>> {
        self.client()
            .get(&self.key(name), None)
            .await
            .unwrap()
            .map(|(body, _)| body.to_vec())
    }

    pub(crate) fn key(&self, name: &str) -> Key {
        Key::new(format!("{}{name}", self.config.bucket.prefix)).unwrap()
    }

    /// A bucket client without faults.
    pub(crate) fn client(&self) -> Client {
        Client::new(
            self.s3.clone(),
            BucketMetrics::register(&mut Registry::default()),
        )
    }

    /// `store_meta`'s generation.
    pub(crate) async fn generation(&self) -> i64 {
        self.sql()
            .await
            .query_one("SELECT owner_generation FROM store_meta", &[])
            .await
            .unwrap()
            .get(0)
    }

    /// `store_meta`'s `write_id`, as hex.
    pub(crate) async fn write_id(&self) -> String {
        self.sql()
            .await
            .query_one("SELECT encode(owner_write_id, 'hex') FROM store_meta", &[])
            .await
            .unwrap()
            .get(0)
    }

    /// The ownership record, as JSON.
    pub(crate) async fn record(&self) -> serde_json::Value {
        serde_json::from_slice(&self.object("meta/owner").await.expect("a record")).unwrap()
    }
}

impl Drop for TestStore {
    fn drop(&mut self) {
        if self.keep_database {
            return;
        }
        let server = self.server.clone();
        let mut statements = vec![
            format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.database),
            format!("DROP ROLE IF EXISTS {}", self.role),
        ];
        if self.login != self.role {
            statements.push(format!("DROP ROLE IF EXISTS {}", self.login));
        }
        // Its own thread and runtime: a drop cannot await.
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let admin = connect(&server).await;
                for statement in &statements {
                    if let Err(error) = admin.batch_execute(statement).await {
                        println!("left behind: {statement}: {error}");
                    }
                }
            });
        })
        .join()
        .unwrap();
    }
}

/// Waits until `done` answers true.
pub(crate) async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done().await {
        assert!(Instant::now() < deadline, "{what}: not within 30 s");
        sleep(Duration::from_millis(20)).await;
    }
}

/// A session that holds what `statements` lock, inside a transaction, until it
/// is told to end it.
pub(crate) struct Held(tokio_postgres::Client);

impl Held {
    pub(crate) async fn commit(self) {
        self.0.batch_execute("COMMIT").await.unwrap();
    }

    pub(crate) async fn rollback(self) {
        self.0.batch_execute("ROLLBACK").await.unwrap();
    }
}

impl TestStore {
    /// What Postgres logged of a statement it gave up on: a deadlock, with
    /// who waited for whom, or a timeout, with the statement.
    pub(crate) fn postgres_errors(&self) -> String {
        let log = match &self.server.get_hosts()[0] {
            // The services run without containers log beside their socket.
            #[cfg(unix)]
            Host::Unix(dir) => std::fs::read_to_string(dir.join("postgres.log")).ok(),
            _ => None,
        };
        let log = log.or_else(|| {
            let container = std::env::var("REEF_STORE_TEST_PG_CONTAINER").ok()?;
            let output = std::process::Command::new("docker")
                .args(["logs", "--tail", "2000", &container])
                .output()
                .ok()?;
            Some(String::from_utf8_lossy(&output.stderr).into_owned())
        });
        let Some(log) = log else {
            return "no Postgres log to read".to_owned();
        };
        let lines: Vec<&str> = log.lines().collect();
        let mut wanted = Vec::new();
        for (at, line) in lines.iter().enumerate() {
            if ["deadlock detected", "lock timeout", "statement timeout"]
                .iter()
                .any(|reason| line.contains(reason))
            {
                wanted.extend_from_slice(&lines[at..lines.len().min(at + 12)]);
            }
        }
        wanted[wanted.len().saturating_sub(120)..].join("\n")
    }

    pub(crate) async fn hold(&self, statements: &str) -> Held {
        let sql = self.sql().await;
        sql.batch_execute(&format!("BEGIN; {statements}"))
            .await
            .unwrap();
        Held(sql)
    }

    /// From now on a `CreateRepository` waits at its commit, until what this
    /// answers is let go.
    pub(crate) async fn hold_creations(&self) -> Held {
        self.sql()
            .await
            .batch_execute(
                "CREATE FUNCTION wait_for_the_test() RETURNS trigger LANGUAGE plpgsql AS
                     $$ BEGIN
                         SET LOCAL lock_timeout = 0;
                         PERFORM pg_advisory_xact_lock(7, 7);
                         RETURN NULL;
                     END $$;
                 CREATE CONSTRAINT TRIGGER held AFTER INSERT ON repositories
                     DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
                     EXECUTE FUNCTION wait_for_the_test();",
            )
            .await
            .unwrap();
        self.hold("SELECT pg_advisory_xact_lock(7, 7)").await
    }

    /// Waits until `count` of the replicas' statements wait for a lock.
    pub(crate) async fn until_blocked(&self, count: i64) {
        let sql = self.sql().await;
        until("a replica waits for the lock", async || {
            sql.query_one(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE usename = $1 AND wait_event_type = 'Lock'",
                &[&self.role],
            )
            .await
            .unwrap()
            .get::<_, i64>(0)
                == count
        })
        .await;
    }
}

async fn connect(config: &tokio_postgres::Config) -> tokio_postgres::Client {
    let (client, connection) = config.connect(NoTls).await.unwrap();
    tokio::spawn(connection);
    client
}

/// The keyword form of `server`'s address, for `user` and `database`.
fn url(server: &tokio_postgres::Config, user: &str, database: &str) -> String {
    let host = match &server.get_hosts()[0] {
        Host::Tcp(name) => name.clone(),
        #[cfg(unix)]
        Host::Unix(path) => path.display().to_string(),
    };
    let port = server.get_ports().first().copied().unwrap_or(5432);
    format!("host='{host}' port={port} user={user} dbname={database}")
}
