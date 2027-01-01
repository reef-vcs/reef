//! The ownership fence against a real primary and synchronous standby (ADR 0129
//! decision 8). Each test makes its own pair, promotes the standby and moves the
//! database's address, while the old primary keeps running with the connections
//! it has. Ignored by default: see the crate's README.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and the runs are said on stdout"
)]

mod support;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use hyper::body::Bytes;
use reef_api::store::auth::Scope;
use reef_api::store::v1::GetRepositoryRequest;
use reef_store::bucket::Condition;
use reef_store::clock::{Clock, SystemClock};
use reef_store::testing::{Knobs, ManualClock};
use reef_store::{Seams, Server, Store};
use support::TestServices;
use support::client;
use support::postgres::{NEW, OLD, Servers, session};
use support::store::{BY_HAND, CALLER, TestStore, add_operations, caller, create_request, until};
use tokio::net::{TcpListener, UnixStream};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout};

/// The address of the database, which an operator moves. A connection stays with
/// the server it was made to.
struct Address {
    port: u16,
    to: Arc<Mutex<PathBuf>>,
}

impl Address {
    async fn new(to: PathBuf) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let to = Arc::new(Mutex::new(to));
        let at = to.clone();
        tokio::spawn(async move {
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                let path = at.lock().unwrap().clone();
                tokio::spawn(async move {
                    if let Ok(mut server) = UnixStream::connect(path).await {
                        drop(tokio::io::copy_bidirectional(&mut client, &mut server).await);
                    }
                });
            }
        });
        Self { port, to }
    }

    fn move_to(&self, to: PathBuf) {
        *self.to.lock().unwrap() = to;
    }
}

struct Pair {
    store: TestStore,
    address: Address,
    servers: Servers,
}

impl Pair {
    async fn start() -> Self {
        let servers = Servers::pair().expect("PG_BIN: the directory of initdb and pg_ctl");
        let old = session(&servers.superuser(OLD, "postgres")).await;
        old.batch_execute("ALTER SYSTEM SET synchronous_standby_names = '*'")
            .await
            .unwrap();
        old.batch_execute("SELECT pg_reload_conf()").await.unwrap();
        until("the standby is synchronous", async || {
            old.query_opt(
                "SELECT 1 FROM pg_stat_replication WHERE sync_state = 'sync'",
                &[],
            )
            .await
            .unwrap()
            .is_some()
        })
        .await;
        let services = TestServices::from_env()
            .expect("the S3 server of scripts/store-services.sh")
            .on_socket(servers.dir(), OLD);
        let mut store = TestStore::new(&services).await;
        // Its database is dropped with its server, which by then may acknowledge nothing.
        store.leave_database();
        let address = Address::new(servers.socket(OLD)).await;
        store.config.ownership.instance = Some("production".to_owned());
        store.config.database.url = format!(
            "host=127.0.0.1 port={} user={name} dbname={name}",
            address.port,
            name = store.name()
        );
        store.init().await;
        Self {
            store,
            address,
            servers,
        }
    }

    async fn open(&self, knobs: Knobs, clock: Arc<dyn Clock>) -> Store {
        Store::open_with(&self.store.config, self.store.s3.clone(), clock, knobs)
            .await
            .unwrap()
    }

    async fn promote(&self) {
        let new = session(&self.servers.superuser(NEW, "postgres")).await;
        new.batch_execute("SELECT pg_promote(true)").await.unwrap();
    }

    /// The standby is promoted and the address moved to it.
    async fn fail_over(&self) {
        self.promote().await;
        self.address.move_to(self.servers.socket(NEW));
    }

    /// A superuser's session on the store's database, on the server at `port`.
    async fn sql(&self, port: u16) -> tokio_postgres::Client {
        session(&self.servers.superuser(port, self.store.name())).await
    }

    /// Writes the record as another database's takeover does.
    async fn another_database_takes_over(&self) {
        let mut record = self.store.record().await;
        record["owner_id"] = "77".repeat(16).into();
        record["generation"] = (record["generation"].as_i64().unwrap() + 1).into();
        self.store
            .client()
            .put(
                &self.store.key("meta/owner"),
                Bytes::from(serde_json::to_vec(&record).unwrap()),
                Condition::None,
            )
            .await
            .unwrap();
    }
}

/// `made`, `unanswered` within 3 s, `held back` because as many writes as may
/// wait already do, or `refused` for any other reason.
async fn create(replica: &Store, name: &str) -> &'static str {
    let request = create_request(name);
    let caller = caller();
    match timeout(
        Duration::from_secs(3),
        replica.create_repository(&caller, request),
    )
    .await
    {
        Err(_) => "unanswered",
        Ok(Ok(_)) => "made",
        Ok(Err(status)) => {
            let detail = reef_api::error::detail(&status);
            match detail.and_then(|detail| detail.metadata.get("cause").cloned()) {
                Some(cause) if cause == "writes_waiting" => "held back",
                _ => "refused",
            }
        }
    }
}

/// Creates `count` repositories in turn, and says when after `promoted` the
/// first was made.
async fn creations(
    replica: &Store,
    name: &str,
    count: usize,
    promoted: Instant,
) -> Vec<&'static str> {
    let mut answers = Vec::new();
    for i in 0..count {
        let answer = create(replica, &format!("{name}-{i}")).await;
        if answer == "made" && !answers.contains(&"made") {
            let after = promoted.elapsed().as_secs_f64();
            println!("{name}: a create is made {after:.1} s after the promotion");
        }
        answers.push(answer);
        sleep(Duration::from_millis(200)).await;
    }
    answers
}

/// `answers` as runs: `[("unanswered", 4), ("made", 36)]`.
fn runs(answers: &[&'static str]) -> Vec<(&'static str, usize)> {
    let mut runs: Vec<(&str, usize)> = Vec::new();
    for answer in answers {
        match runs.last_mut() {
            Some((last, count)) if last == answer => *count += 1,
            _ => runs.push((answer, 1)),
        }
    }
    runs
}

/// Run 1, at production intervals: two replicas with connections to the old
/// primary, asked from `after` the promotion.
async fn two_replicas_asked_from(after: Duration) -> [Vec<&'static str>; 2] {
    let pair = Pair::start().await;
    let clock = Arc::new(SystemClock);
    let a = pair.open(Knobs::default(), clock.clone()).await;
    let b = pair.open(Knobs::default(), clock).await;
    until("both are owner-valid", async || {
        a.hooks().is_owner_valid() && b.hooks().is_owner_valid()
    })
    .await;
    // Several pooled connections each.
    for (replica, prefix) in [(&a, "wa"), (&b, "wb")] {
        futures::future::join_all(
            (0..4).map(|i| async move { create(replica, &format!("{prefix}-{i}")).await }),
        )
        .await;
    }
    pair.fail_over().await;
    let promoted = Instant::now();
    sleep(after).await;
    let (x, y) = tokio::join!(
        creations(&a, "a", 40, promoted),
        creations(&b, "b", 40, promoted)
    );
    println!("asked from {after:?}: A {:?}, B {:?}", runs(&x), runs(&y));
    [x, y]
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PG_BIN and the S3 server; see the README"]
async fn run_1_a_holder_whose_pool_stayed_behind_writes_again() {
    for answers in two_replicas_asked_from(Duration::from_secs(40)).await {
        assert_eq!(runs(&answers), [("made", 40)]);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PG_BIN and the S3 server; see the README"]
async fn run_1_from_the_promotion_on_only_the_first_requests_are_unanswered() {
    for answers in two_replicas_asked_from(Duration::from_secs(1)).await {
        // A commit on the old primary is never acknowledged, and keeps one of
        // the four shares of a pool of 8 until the record has advanced twice.
        // With all four kept, a create is held back until then.
        let runs_of = runs(&answers);
        let shape: Vec<_> = runs_of.iter().map(|(answer, _)| *answer).collect();
        assert!(
            matches!(
                shape[..],
                ["unanswered", "made"] | ["unanswered", "held back", "made"]
            ),
            "{runs_of:?}"
        );
        assert!(runs_of[0].1 <= 4, "{runs_of:?}");
        assert!(
            answers[20..].iter().all(|answer| *answer == "made"),
            "{:?}",
            runs(&answers)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PG_BIN and the S3 server; see the README"]
async fn run_2_an_unacknowledged_repository_is_never_keyed() {
    let pair = Pair::start().await;
    let replica = pair.open(BY_HAND, Arc::new(SystemClock)).await;
    assert_eq!(replica.hooks().beat().await, "advanced");
    assert_eq!(create(&replica, "before").await, "made");
    pair.fail_over().await;
    // Its commit waits on the old primary for a standby that has left it.
    assert_eq!(create(&replica, "lost").await, "unanswered");
    let old = pair.sql(OLD).await;
    old.batch_execute(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE wait_event = 'SyncRep'",
    )
    .await
    .unwrap();
    until("the commit shows on the old primary", async || {
        old.query_one("SELECT count(*) FROM repositories WHERE name = 'lost'", &[])
            .await
            .unwrap()
            .get::<_, i64>(0)
            == 1
    })
    .await;
    let id: i64 = old
        .query_one("SELECT repo_id FROM repositories WHERE name = 'lost'", &[])
        .await
        .unwrap()
        .get(0);
    // The replica's next connections are to the old primary too.
    pair.address.move_to(pair.servers.socket(OLD));
    replica.hooks().poll().await;
    assert!(replica.hooks().is_owner_valid());

    let shown = timeout(
        Duration::from_secs(10),
        replica.get_repository(
            &CALLER,
            GetRepositoryRequest {
                repository: "lost".to_owned(),
            },
        ),
    )
    .await;

    let key = format!("l/{:016x}/log/{:016x}/{:016x}", id.cast_unsigned(), 1, 1);
    let keyed = pair.store.object(&key).await.is_some();
    println!("GetRepository of the lost one: {shown:?}; its key is in the bucket: {keyed}");
    assert!(!keyed, "a position the new primary never had is keyed");
    assert!(!matches!(shown, Ok(Ok(_))), "it is shown: {shown:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PG_BIN and the S3 server; see the README"]
async fn run_3_a_commit_that_shows_late_on_the_old_primary_extends_nothing() {
    let pair = Pair::start().await;
    let clock = Arc::new(ManualClock::default());
    let old = pair.sql(OLD).await;
    let end_waits = async || {
        old.batch_execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE wait_event = 'SyncRep'",
        )
        .await
        .unwrap();
        sleep(Duration::from_millis(300)).await;
    };
    let a = pair.open(BY_HAND, clock.clone()).await;
    a.hooks().poll().await;
    assert_eq!(a.hooks().beat().await, "advanced");
    a.hooks().poll().await;
    assert!(a.hooks().is_owner_valid());
    // Two standbys are asked for and one is there: it gets every commit, and
    // none is acknowledged.
    old.batch_execute("ALTER SYSTEM SET synchronous_standby_names = '2 (*)'")
        .await
        .unwrap();
    old.batch_execute("SELECT pg_reload_conf()").await.unwrap();
    sleep(Duration::from_millis(500)).await;
    println!("A beats, and its commit waits: {}", a.hooks().beat().await);
    let new = session(&pair.servers.superuser(NEW, "postgres")).await;
    new.batch_execute("SELECT pg_promote(true)").await.unwrap();
    // B reaches the new primary while A's address still names the old one.
    let there = Address::new(pair.servers.socket(NEW)).await;
    let mut config = pair.store.config.clone();
    config.database.url = config.database.url.replace(
        &format!("port={}", pair.address.port),
        &format!("port={}", there.port),
    );
    let b = Store::open_with(&config, pair.store.s3.clone(), clock.clone(), BY_HAND)
        .await
        .unwrap();
    println!("B beats on the new primary: {}", b.hooks().beat().await);
    drop(b);
    for _ in 0..10 {
        clock.advance(Duration::from_secs(5));
        a.hooks().poll().await;
    }
    end_waits().await;
    println!(
        "the commit shows on the old primary; A beats there: {}",
        a.hooks().beat().await
    );
    end_waits().await;
    a.hooks().poll().await;
    clock.advance(Duration::from_secs(4));
    println!(
        "60 s after the last PUT, A owner-valid: {}",
        a.hooks().is_owner_valid()
    );

    pair.another_database_takes_over().await;
    pair.address.move_to(pair.servers.socket(NEW));
    old.batch_execute(&format!(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = '{}'",
        pair.store.name()
    ))
    .await
    .unwrap();
    for (after, step) in [(0, 0), (10, 10), (31, 21), (60, 29)] {
        clock.advance(Duration::from_secs(step));
        // The first may meet a connection that was just closed.
        create(&a, &format!("retry{after}")).await;
        let made = create(&a, &format!("t{after}")).await;
        let valid = a.hooks().is_owner_valid();
        println!("{after} s after a takeover's PUT: A owner-valid {valid}, creates: {made}");
        if after > 30 {
            assert!(!valid, "{after} s after the takeover's PUT");
            assert_ne!(made, "made", "{after} s after the takeover's PUT");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PG_BIN and the S3 server; see the README"]
async fn run_4_a_replica_behind_the_old_primarys_lock_beats_again() {
    let pair = Pair::start().await;
    let a = pair.open(Knobs::default(), Arc::new(SystemClock)).await;
    let b = pair.open(Knobs::default(), Arc::new(SystemClock)).await;
    until("both are owner-valid", async || {
        a.hooks().is_owner_valid() && b.hooks().is_owner_valid()
    })
    .await;
    create(&b, "b").await;
    pair.fail_over().await;
    let new = pair.sql(NEW).await;
    let generation = async || {
        new.query_one("SELECT owner_generation FROM store_meta", &[])
            .await
            .unwrap()
            .get::<_, i64>(0)
    };
    let at = generation().await;
    let started = Instant::now();
    timeout(Duration::from_secs(60), async {
        while generation().await == at {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("an advance");
    println!(
        "first advance on the new primary: {:.1} s after the promotion",
        started.elapsed().as_secs_f64()
    );
    drop(a);
    // A lone B, whichever server its sessions are on.
    let (at, started) = (generation().await, Instant::now());
    let mut lapsed = Duration::ZERO;
    let mut last = Instant::now();
    while generation().await < at + 2 {
        assert!(
            started.elapsed() < Duration::from_secs(90),
            "B is locked out"
        );
        sleep(Duration::from_millis(50)).await;
        if !b.hooks().is_owner_valid() {
            lapsed += last.elapsed();
        }
        last = Instant::now();
    }
    let made = create(&b, "b2").await;
    println!(
        "A stopped: B advanced twice within {:.1} s, not owner-valid for {:.1} s; creates: {made}",
        started.elapsed().as_secs_f64(),
        lapsed.as_secs_f64()
    );
    assert_eq!(lapsed, Duration::ZERO);
    assert_eq!(made, "made");
}

/// The old primary shows a position that no standby has, and the new primary's
/// replica keys its own there. A replica whose lease has run out reads both
/// servers, and what the old one says blocks nothing.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PG_BIN and the S3 server; see the README"]
async fn run_5_a_replica_without_a_lease_blocks_nothing_on_the_new_primary() {
    let pair = Pair::start().await;
    let clock = Arc::new(ManualClock::default());
    let before = pair.open(BY_HAND, Arc::new(SystemClock)).await;
    let reader = pair.open(BY_HAND, clock.clone()).await;
    assert_eq!(before.hooks().beat().await, "advanced");
    assert!(reader.hooks().poll().await);
    assert_eq!(create(&before, "r").await, "made");
    let gets = async |replica: &Store, name: &str, at_once: usize| {
        let request = || GetRepositoryRequest {
            repository: name.to_owned(),
        };
        futures::future::join_all((0..at_once).map(|_| {
            timeout(
                Duration::from_secs(3),
                replica.get_repository(&CALLER, request()),
            )
        }))
        .await
    };
    // Connections to the old primary, which the reader's pool keeps.
    gets(&reader, "r", 4).await;
    pair.fail_over().await;

    let old = pair.sql(OLD).await;
    old.batch_execute("SET synchronous_commit = local")
        .await
        .unwrap();
    let new = pair.sql(NEW).await;
    let id: i64 = new
        .query_one("SELECT repo_id FROM repositories WHERE name = 'r'", &[])
        .await
        .unwrap()
        .get(0);
    add_operations(&old, id, 2, 2, "never acknowledged").await;
    add_operations(&new, id, 2, 2, "the new primary's").await;
    let after = pair.open(BY_HAND, Arc::new(SystemClock)).await;
    assert_eq!(after.hooks().beat().await, "advanced");
    let shown = gets(&after, "r", 1).await.remove(0).unwrap().unwrap();
    assert_eq!(shown.repository.unwrap().head_sequence, 2);

    clock.advance(Duration::from_secs(31));
    // More at once than the pool holds old connections, so it has both.
    gets(&reader, "absent", 8).await;
    for _ in 0..10 {
        gets(&reader, "r", 5).await;
    }

    let blocked: Option<i64> = new
        .query_one(
            "SELECT blocked_sequence FROM repositories WHERE repo_id = $1",
            &[&id],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(blocked, None, "the new primary's repository is blocked");
    gets(&after, "r", 1).await.remove(0).unwrap().unwrap();
}

/// A replica that serves, with connections to the old primary, which stays up.
/// One token is revoked on the new primary as soon as it is promoted, and one
/// once the replica writes there.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PG_BIN and the S3 server; see the README"]
async fn run_6_a_token_revoked_on_the_new_primary_stops_within_30_s() {
    let pair = Pair::start().await;
    let config = &pair.store.config;
    let admin = client::token(config, Scope::Admin).await;
    let at_once = client::token(config, Scope::Read).await;
    let later = client::token(config, Scope::Read).await;
    let server = Server::start(config, Seams::default()).await.unwrap();
    until("the replica is owner-valid", async || {
        server.store().hooks().is_owner_valid()
    })
    .await;
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();
    client::create(&channel, &admin, "before").await.unwrap();
    // Longer than the reading's interval, so that whatever it keeps of the old
    // primary's is made by now.
    sleep(Duration::from_secs(7)).await;
    let revoke = async |token: &str| {
        let id = token.split('_').nth(1).unwrap();
        reef_store::revoke_token(config, None, &SystemClock, id)
            .await
            .unwrap();
        Instant::now()
    };
    let answered = async |token: &str| client::store_info(&channel, token).await.is_ok();
    pair.fail_over().await;
    let promoted = Instant::now();
    // Each token, when it was revoked and when it was last answered after that.
    let mut tokens = [
        (&at_once, Some(revoke(&at_once).await), 0.0),
        (&later, None, 0.0),
    ];
    let mut tries = 0;
    while tokens[1]
        .1
        .is_none_or(|revoked: Instant| revoked.elapsed() < Duration::from_secs(45))
    {
        for (token, revoked, last) in &mut tokens {
            if let Some(revoked) = revoked
                && answered(token).await
            {
                *last = revoked.elapsed().as_secs_f64();
            }
        }
        if tokens[1].1.is_none() {
            tries += 1;
            let name = format!("after-{tries}");
            let made = client::create(&channel, &admin, &name);
            if matches!(timeout(Duration::from_secs(1), made).await, Ok(Ok(_))) {
                let after = promoted.elapsed().as_secs_f64();
                println!("the replica writes to the new primary {after:.1} s after the promotion");
                tokens[1].1 = Some(revoke(&later).await);
            }
            assert!(promoted.elapsed() < Duration::from_secs(90), "no write");
        }
        sleep(Duration::from_millis(100)).await;
    }
    for ((_, _, last), when) in tokens.iter().zip(["at the promotion", "once it writes"]) {
        println!("revoked {when}: last answered {last:.1} s later");
    }
    for (_, _, last) in tokens {
        assert!(last < 30.0, "answered {last:.1} s after it was revoked");
    }
}

/// As run 6, with no new connection to be had after the promotion, as when the
/// new primary has no slot left, and callers that keep the pool busy. The
/// replica's connections to the old primary are all it can read the tokens
/// over.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PG_BIN and the S3 server; see the README"]
async fn run_7_with_no_new_connection_a_revoked_token_stops_within_53_s() {
    let pair = Pair::start().await;
    let config = &pair.store.config;
    let token = client::token(config, Scope::Read).await;
    let server = Server::start(config, Seams::default()).await.unwrap();
    until("the replica is owner-valid", async || {
        server.store().hooks().is_owner_valid()
    })
    .await;
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();
    let revoked = Arc::new(OnceLock::<Instant>::new());
    let last = Arc::new(AtomicU64::new(0));
    let mut callers = JoinSet::new();
    for _ in 0..60 {
        let (channel, token) = (channel.clone(), token.clone());
        let (revoked, last) = (revoked.clone(), last.clone());
        callers.spawn(async move {
            loop {
                if client::store_info(&channel, &token).await.is_err() {
                    sleep(Duration::from_millis(50)).await;
                } else if let Some(revoked) = revoked.get() {
                    let after = u64::try_from(revoked.elapsed().as_millis()).unwrap();
                    last.fetch_max(after, Ordering::Relaxed);
                }
            }
        });
    }
    // Longer than a beat, so that the callers are all under way.
    sleep(Duration::from_secs(12)).await;

    pair.promote().await;
    pair.address.move_to(pair.servers.dir().join("nowhere"));
    // The operator reaches the new primary by an address of its own.
    let there = Address::new(pair.servers.socket(NEW)).await;
    let mut operator = config.clone();
    operator.database.url = operator.database.url.replace(
        &format!("port={}", pair.address.port),
        &format!("port={}", there.port),
    );
    let id = token.split('_').nth(1).unwrap();
    reef_store::revoke_token(&operator, None, &SystemClock, id)
        .await
        .unwrap();
    revoked.set(Instant::now()).unwrap();
    sleep(Duration::from_secs(70)).await;

    let last = Duration::from_millis(last.load(Ordering::Relaxed)).as_secs_f64();
    println!("last answered {last:.1} s after it was revoked");
    assert!(last > 0.0, "no caller was answered after the revocation");
    assert!(last < 53.0, "answered {last:.1} s after it was revoked");
}
