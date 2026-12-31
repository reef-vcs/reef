//! What a restore of the database, and a copy of the bucket, must not do
//! (R4.18, ADR 0129's amendment of 2026-12-31).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

use std::io::Read as _;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use reef_api::error::STORE_TOKEN_INVALID;
use reef_store::bucket::fault::{FailPoint, FaultBucket, KeyMatch};
use reef_store::bucket::{Bucket, Condition, Key, List};
use reef_store::clock::SystemClock;
use reef_store::config::Config;
use reef_store::testing::{Knobs, Timings};
use reef_store::{Seams, Server, ServerHandle, StartError, Store};
use tokio::time::{Instant, sleep};
use tonic::transport::Channel;

use crate::support::TestServices;
use crate::support::client;
use crate::support::postgres::{OLD, Servers, session};
use crate::support::serve::Served;
use crate::support::store::{BY_HAND, CALLER, TestStore, cause, create_request, until};

mod support;

/// The binary, on the configuration file of `config`.
fn reef_store(config: &Config, command: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    std::fs::write(&file, toml::to_string(config).unwrap()).unwrap();
    Command::new(env!("CARGO_BIN_EXE_reef-store"))
        .arg("--config")
        .arg(&file)
        .args(command)
        .env_remove("RUST_LOG")
        .env_remove("REEF_LOG")
        .env_remove("REEF_LOG_FORMAT")
        .output()
        .unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// A new token of `scope`, as the binary prints it, and its id.
fn new_token(config: &Config, scope: &str) -> (String, String) {
    let made = reef_store(
        config,
        &["token", "create", "--scope", scope, "--label", "a test"],
    );
    assert!(made.status.success(), "{}", stderr(&made));
    let token = String::from_utf8_lossy(&made.stdout).trim().to_owned();
    let id = token.split('_').nth(1).unwrap().to_owned();
    (token, id)
}

/// How `serve` on `config` exits, and what it said. It must not serve.
async fn serve_exits(config: &Config) -> (Option<i32>, String) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    std::fs::write(&file, toml::to_string(config).unwrap()).unwrap();
    let mut serving = Command::new(env!("CARGO_BIN_EXE_reef-store"))
        .arg("--config")
        .arg(&file)
        .arg("serve")
        .env_remove("RUST_LOG")
        .env_remove("REEF_LOG")
        .env_remove("REEF_LOG_FORMAT")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = serving.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            serving.kill().unwrap();
            serving.wait().unwrap();
            panic!("`serve` went on serving from a copy of the store's files");
        }
        sleep(Duration::from_millis(50)).await;
    };
    let mut said = String::new();
    serving
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();
    (status.code(), said)
}

/// Every key in the bucket that starts with `prefix`.
async fn keys_under(store: &TestStore, prefix: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut continuation = None;
    loop {
        let page = store
            .s3
            .list(&List {
                prefix,
                delimiter: None,
                start_after: None,
                max_keys: 1000,
                continuation: continuation.as_deref(),
            })
            .await
            .unwrap();
        keys.extend(page.keys.into_iter().map(|(key, _)| key));
        continuation = page.next;
        if continuation.is_none() {
            return keys;
        }
    }
}

/// The names under `meta/kept/`.
async fn notes(store: &TestStore) -> Vec<String> {
    let under = format!("{}meta/kept/", store.config.bucket.prefix);
    let keys = keys_under(store, &under).await;
    keys.iter()
        .map(|key| key[under.len()..].to_owned())
        .collect()
}

async fn put(store: &TestStore, name: &str, body: &str) {
    store
        .s3
        .put(&store.key(name), body.to_owned().into(), Condition::None)
        .await
        .unwrap();
}

/// The note of the signing key `key_id`.
async fn key_note(store: &TestStore, key_id: &str) -> serde_json::Value {
    let note = store.object(&format!("meta/kept/key/{key_id}")).await;
    serde_json::from_slice(&note.expect("a note of the key")).unwrap()
}

/// Every signing key: its id, its KEK's id and whether it is current.
async fn signing_keys(store: &TestStore) -> Vec<(String, String, bool)> {
    let found = store
        .sql()
        .await
        .query(
            "SELECT key_id, kek_id, retired_at IS NULL FROM signing_keys ORDER BY created_at",
            &[],
        )
        .await
        .unwrap();
    found
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect()
}

/// Every object under `store`'s prefix, copied under another one, and the
/// configuration that names the copy.
async fn copy_of_the_files(store: &TestStore) -> Config {
    let from = store.config.bucket.prefix.clone();
    let mut copy = store.config.clone();
    copy.bucket.prefix = format!("{}-copy/", from.trim_end_matches('/'));
    for key in keys_under(store, &from).await {
        let to = format!("{}{}", copy.bucket.prefix, &key[from.len()..]);
        let (body, _) = store
            .s3
            .get(&Key::new(key).unwrap(), None)
            .await
            .unwrap()
            .unwrap();
        store
            .s3
            .put(&Key::new(to).unwrap(), body, Condition::None)
            .await
            .unwrap();
    }
    copy
}

/// A bucket that takes no write under `meta/`, through all the client's tries.
fn takes_no_note(store: &TestStore) -> Arc<FaultBucket> {
    let bucket = store.faults();
    for _ in 0..3 {
        bucket.fail(KeyMatch::Meta, FailPoint::Put);
    }
    bucket
}

/// What a command that did its work and left no note says.
fn unnoted<T: std::fmt::Debug>(result: Result<T, StartError>) -> String {
    let error = result.expect_err("it succeeded with no note");
    assert!(matches!(error, StartError::Unnoted { .. }), "{error:?}");
    assert_eq!(error.exit_code(), 1);
    error.to_string()
}

/// A replica that wrote a copy of the files, with the store's own database,
/// would leave the real ones without what the database names.
#[tokio::test(flavor = "multi_thread")]
async fn serve_refuses_a_copy_of_the_stores_files() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    // The store runs, and its heartbeat writes the record that is copied.
    let _running = Served::start(&store).await;
    let copy = copy_of_the_files(&store).await;

    let (code, said) = serve_exits(&copy).await;

    assert_eq!(code, Some(2), "{said}");
    assert!(said.contains("bucket.instance"), "{said}");
    for prefix in [&store.config.bucket.prefix, &copy.bucket.prefix] {
        assert!(said.contains(prefix.as_str()), "{said}");
    }
    let initialized = reef_store(&copy, &["init"]);
    let said = stderr(&initialized);
    assert_eq!(initialized.status.code(), Some(2), "{said}");
    assert!(said.contains("bucket.instance"), "{said}");
}

/// A recovery forgets what was done after its point. A token revoked then
/// must not work again on the recovered database.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_revoked_after_the_recovery_point_stays_revoked() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let Some(server) = Servers::primary() else {
        assert!(
            std::env::var("REEF_STORE_TESTS_REQUIRE_SERVICES").as_deref() != Ok("1"),
            "no initdb: set PG_BIN"
        );
        println!("skipped: no initdb (PG_BIN unset)");
        return;
    };
    let mut store = TestStore::new(&services.on_socket(server.dir(), OLD)).await;
    // Its database goes with its server.
    store.leave_database();
    store.init().await;
    let (keeper, _) = new_token(&store.config, "read");
    let (leaver, leaver_id) = new_token(&store.config, "read");
    server.back_up();
    session(&server.superuser(OLD, store.name()))
        .await
        .batch_execute("SELECT pg_create_restore_point('before_the_revocation')")
        .await
        .unwrap();
    // The store beats after the point, as a running one does.
    store.owner().await;
    let revoked = reef_store(&store.config, &["token", "revoke", &leaver_id]);
    assert!(revoked.status.success(), "{}", stderr(&revoked));
    let rotated = reef_store(&store.config, &["key", "rotate"]);
    assert!(rotated.status.success(), "{}", stderr(&rotated));
    let retired = signing_keys(&store).await[0].0.clone();

    server.recover_to("before_the_revocation");

    // The database has forgotten the revocation.
    let listed = reef_store(&store.config, &["token", "list"]);
    let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
    let line = listed.lines().find(|line| line.starts_with(&leaver_id));
    assert!(line.is_some_and(|line| line.contains("live")), "{listed}");
    let recovered = Served::start(&store).await;
    let channel = recovered.connect().await.unwrap();
    client::store_info(&channel, &keeper).await.unwrap();
    let refused = client::store_info(&channel, &leaver)
        .await
        .expect_err("the revoked token works again");
    let detail = reef_api::error::detail(&refused).unwrap();
    assert_eq!(detail.reason, STORE_TOKEN_INVALID, "{refused:?}");
    assert_eq!(detail.metadata["state"], "revoked");

    // The retired key signs again as far as the database knows, and the store
    // says so.
    let after = signing_keys(&store).await;
    assert_eq!(after.len(), 1);
    assert_eq!((&after[0].0, after[0].2), (&retired, true));
    let warned = |event: &serde_json::Value| {
        let message = event["message"].as_str().unwrap_or_default();
        message.contains("was retired")
    };
    recovered.logs("the retired key", warned).await;
    assert!(key_note(&store, &retired).await["retired_at_ms"].is_number());
    // What the restored database does now is its own: it does not own the
    // bucket, so it writes no note.
    let before = notes(&store).await;
    let (_, late) = new_token(&store.config, "read");
    let refused = reef_store(&store.config, &["token", "revoke", &late]);
    assert_eq!(refused.status.code(), Some(1), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("lacks the ownership record's last commit"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(notes(&store).await, before);
}

/// A store on a Postgres of the test's own, backed up and ready for a
/// recovery, with a token that stays and one that will be revoked.
struct Recoverable {
    store: TestStore,
    keeper: String,
    leaver: String,
    leaver_id: String,
    // Last, so that the store is dropped before its server is.
    server: Servers,
}

impl Recoverable {
    async fn new(services: TestServices) -> Option<Self> {
        let Some(server) = Servers::primary() else {
            assert!(
                std::env::var("REEF_STORE_TESTS_REQUIRE_SERVICES").as_deref() != Ok("1"),
                "no initdb: set PG_BIN"
            );
            println!("skipped: no initdb (PG_BIN unset)");
            return None;
        };
        let mut store = TestStore::new(&services.on_socket(server.dir(), OLD)).await;
        // Its database goes with its server.
        store.leave_database();
        store.init().await;
        let (keeper, _) = new_token(&store.config, "read");
        let (leaver, leaver_id) = new_token(&store.config, "read");
        server.back_up();
        Some(Self {
            store,
            keeper,
            leaver,
            leaver_id,
            server,
        })
    }

    async fn superuser(&self) -> tokio_postgres::Client {
        session(&self.server.superuser(OLD, self.store.name())).await
    }

    async fn mark_the_point(&self) {
        self.superuser()
            .await
            .batch_execute("SELECT pg_create_restore_point('before_the_revocation')")
            .await
            .unwrap();
    }

    fn revoke(&self) {
        let revoked = reef_store(&self.store.config, &["token", "revoke", &self.leaver_id]);
        assert!(revoked.status.success(), "{}", stderr(&revoked));
    }

    fn recover(&self) {
        tokio::task::block_in_place(|| self.server.recover_to("before_the_revocation"));
    }
}

/// A server in this process, which goes on running while the database under it
/// is recovered. It beats once, as it starts.
struct Running {
    server: ServerHandle,
    channel: Channel,
}

impl Running {
    async fn start(config: &Config, bucket: Arc<dyn Bucket>) -> Self {
        let timings = Timings {
            replica: Knobs {
                beat: Duration::from_secs(3600),
                ..Knobs::default()
            },
            token_poll: Duration::from_secs(1),
            token_age_limit: Duration::from_secs(4),
            ..Timings::default()
        };
        let mut seams = Seams::default().with_timings(timings);
        seams.bucket = Some(bucket);
        let server = Server::start(config, seams).await.unwrap();
        let channel = client::connect(server.api_addr(), &server.pin())
            .await
            .unwrap();
        Self { server, channel }
    }

    /// Waits until this server has read the database as it is now: it answers
    /// a token made just now.
    async fn reads(&self, config: &Config) {
        let (made, _) = new_token(config, "read");
        until("the server reads the database", async || {
            client::store_info(&self.channel, &made).await.is_ok()
        })
        .await;
    }

    async fn refuses_as_revoked(&self, token: &str) -> bool {
        client::store_info(&self.channel, token)
            .await
            .is_err_and(|status| {
                reef_api::error::detail(&status).is_some_and(|detail| {
                    detail.metadata.get("state").is_some_and(|s| s == "revoked")
                })
            })
    }
}

/// A replica that read a revocation goes on refusing the token when the
/// database is recovered to before it, though its row still covers the
/// ownership record, or though it holds no lease to judge the row by. The
/// bucket was away from the command, so no note says it: only memory does.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_replica_remembers_the_revocations_it_read() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let Some(at) = Recoverable::new(services).await else {
        return;
    };
    let owner = Running::start(&at.store.config, at.store.s3.clone()).await;
    until("the owner beats", async || at.store.generation().await == 2).await;
    let mut elsewhere = at.store.config.clone();
    elsewhere.ownership.instance = Some("elsewhere".to_owned());
    let bystander = Running::start(&elsewhere, at.store.s3.clone()).await;
    // After the last beat, so the recovered row covers the record.
    at.mark_the_point().await;
    let mut away = at.store.config.clone();
    away.bucket.endpoint = "http://127.0.0.1:1".to_owned();
    let revoked = reef_store(&away, &["token", "revoke", &at.leaver_id]);
    assert_eq!(revoked.status.code(), Some(1), "{}", stderr(&revoked));
    let noted = notes(&at.store).await;
    assert!(
        !noted.contains(&format!("token/{}", at.leaver_id)),
        "{noted:?}"
    );
    for replica in [&owner, &bystander] {
        until("the revocation is read", async || {
            replica.refuses_as_revoked(&at.leaver).await
        })
        .await;
    }

    at.recover();

    for replica in [&owner, &bystander] {
        replica.reads(&at.store.config).await;
    }
    assert!(owner.server.store().hooks().is_owner_valid());
    let refused = (
        owner.refuses_as_revoked(&at.leaver).await,
        bystander.refuses_as_revoked(&at.leaver).await,
    );
    assert_eq!(refused, (true, true), "(the owner, one with no lease)");
}

/// A replica that lost its connections before a revocation never read it. It
/// lists the notes again when its notices come back, and judges no token by a
/// later read until it has: where the list cannot be read, it refuses all.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_replica_lists_the_notes_again_when_its_notices_come_back() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let Some(at) = Recoverable::new(services).await else {
        return;
    };
    // The replicas log in through a role that the test can shut out. That it
    // was shut out is after the restore point, so the recovery lets it in.
    let role = format!("{}_replica", at.store.name());
    at.superuser()
        .await
        .batch_execute(&format!(
            "CREATE ROLE {role} LOGIN IN ROLE {owner};
             ALTER ROLE {role} SET role = {owner}",
            owner = at.store.name()
        ))
        .await
        .unwrap();
    let mut config = at.store.config.clone();
    config.database.url = config.database.url.replace(
        &format!("user={}", at.store.name()),
        &format!("user={role}"),
    );
    assert_ne!(config.database.url, at.store.config.database.url);
    let listing = Running::start(&config, at.store.s3.clone()).await;
    let faults = at.store.faults();
    let unlisting = Running::start(&config, faults.clone()).await;
    for replica in [&listing, &unlisting] {
        client::store_info(&replica.channel, &at.leaver)
            .await
            .unwrap();
    }
    at.mark_the_point().await;
    let superuser = at.superuser().await;
    superuser
        .batch_execute(&format!("ALTER ROLE {role} NOLOGIN"))
        .await
        .unwrap();
    superuser
        .execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = $1",
            &[&role],
        )
        .await
        .unwrap();
    at.revoke();
    for _ in 0..10_000 {
        faults.fail(KeyMatch::Meta, FailPoint::List);
    }

    at.recover();

    listing.reads(&at.store.config).await;
    assert!(
        listing.refuses_as_revoked(&at.leaver).await,
        "a revocation it never read was let back"
    );
    // Its last read, from before the revocation, ages out. The database is
    // back, as the other replica shows, and this one takes nothing from it.
    until(
        "a replica that cannot list refuses every call",
        async || {
            client::store_info(&unlisting.channel, &at.keeper)
                .await
                .is_err()
        },
    )
    .await;
    for _ in 0..25 {
        for token in [&at.keeper, &at.leaver] {
            let refused = client::store_info(&unlisting.channel, token).await;
            assert_eq!(cause(&refused.unwrap_err()), "tokens_unread");
        }
        sleep(Duration::from_millis(200)).await;
    }

    faults.clear();

    unlisting.reads(&at.store.config).await;
    assert!(unlisting.refuses_as_revoked(&at.leaver).await);
    client::store_info(&unlisting.channel, &at.keeper)
        .await
        .unwrap();
}

/// A revocation answers success only once its note is in the bucket. The
/// database has it either way, and the note is written by the command run
/// again or by the next replica to start.
#[tokio::test(flavor = "multi_thread")]
async fn a_revocation_succeeds_only_once_its_note_is_in_the_bucket() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (_, first) = new_token(&store.config, "read");
    let (_, second) = new_token(&store.config, "read");
    let mut away = store.config.clone();
    away.bucket.endpoint = "http://127.0.0.1:1".to_owned();

    let refused = reef_store(&away, &["token", "revoke", &first]);

    let said = stderr(&refused);
    assert_eq!(refused.status.code(), Some(1), "{said}");
    assert!(said.contains("revoked in the database"), "{said}");
    assert!(said.contains("the bucket could not be used"), "{said}");
    assert!(said.contains("`token revoke "), "{said}");
    let listed = reef_store(&store.config, &["token", "list"]);
    let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
    let line = listed.lines().find(|line| line.starts_with(&first));
    assert!(
        line.is_some_and(|line| line.contains("revoked")),
        "{listed}"
    );
    assert_eq!(notes(&store).await, Vec::<String>::new());

    let again = reef_store(&store.config, &["token", "revoke", &first]);
    assert!(again.status.success(), "{}", stderr(&again));
    assert_eq!(notes(&store).await, [format!("token/{first}")]);

    let bucket = takes_no_note(&store);
    let failed = reef_store::revoke_token(&store.config, Some(bucket), &SystemClock, &second).await;
    let said = unnoted(failed);
    assert!(said.contains("injected fault"), "{said}");
    assert!(!notes(&store).await.contains(&format!("token/{second}")));

    store.replica().await;

    let noted = notes(&store).await;
    assert!(noted.contains(&format!("token/{second}")), "{noted:?}");
}

/// A scratch copy of the database, with production's configuration, must not
/// reach production through the bucket.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_on_a_copy_of_the_database_writes_no_note() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (_, id) = new_token(&store.config, "read");
    let copy = format!("{}_copy", store.name());
    store
        .admin()
        .await
        .batch_execute(&format!(
            "CREATE DATABASE {copy} TEMPLATE {name} OWNER {name}",
            name = store.name()
        ))
        .await
        .unwrap();
    let mut scratch = store.over_database(&copy);
    // As a copy started at production's address would be named.
    scratch.ownership.instance = store.record().await["identity"]["instance"]
        .as_str()
        .map(str::to_owned);

    let revoked = reef_store::revoke_token(&scratch, None, &SystemClock, &id).await;
    let rotated = reef_store::rotate_key(&scratch, None, &SystemClock, false).await;
    let rewrapped = reef_store::rewrap_keys(&scratch, None).await;
    let replica =
        Store::open_with(&scratch, store.s3.clone(), Arc::new(SystemClock), BY_HAND).await;

    for said in [unnoted(revoked), unnoted(rotated), unnoted(rewrapped)] {
        assert!(said.contains("names another database"), "{said}");
    }
    replica.unwrap();
    assert_eq!(notes(&store).await, Vec::<String>::new());

    // The store's own database at an address the record does not have.
    let mut elsewhere = store.config.clone();
    elsewhere.ownership.instance = Some("elsewhere".to_owned());
    let said = unnoted(reef_store::revoke_token(&elsewhere, None, &SystemClock, &id).await);
    assert!(said.contains("set ownership.instance"), "{said}");
    assert_eq!(notes(&store).await, Vec::<String>::new());

    store
        .admin()
        .await
        .batch_execute(&format!("DROP DATABASE {copy} WITH (FORCE)"))
        .await
        .unwrap();
}

/// A rotation leaves notes of both keys, and a rewrap rewrites them under the
/// new KEK before it succeeds.
#[tokio::test(flavor = "multi_thread")]
async fn rotate_and_rewrap_keep_the_keys_notes() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    reef_store::rotate_key(&store.config, None, &SystemClock, false)
        .await
        .unwrap();
    let keys = signing_keys(&store).await;
    let (old, new) = (keys[0].0.clone(), keys[1].0.clone());
    assert!(key_note(&store, &old).await["retired_at_ms"].is_number());
    assert!(key_note(&store, &new).await["retired_at_ms"].is_null());
    assert_eq!(key_note(&store, &old).await["kek_id"], keys[0].1.as_str());

    let dir = tempfile::tempdir().unwrap();
    let next = dir.path().join("next");
    std::fs::write(&next, [7_u8; 32]).unwrap();
    store.config.signing.kek_files.insert(0, next);
    let bucket = takes_no_note(&store);
    let failed = reef_store::rewrap_keys(&store.config, Some(bucket)).await;
    let said = unnoted(failed);
    assert!(said.contains("keep the old KEK"), "{said}");
    let moved = signing_keys(&store).await;
    assert_ne!(moved[0].1, keys[0].1, "the rows were resealed");
    assert_eq!(key_note(&store, &old).await["kek_id"], keys[0].1.as_str());

    // Run again, with nothing left to reseal.
    reef_store::rewrap_keys(&store.config, None).await.unwrap();

    for (key_id, kek_id, current) in &moved {
        let note = key_note(&store, key_id).await;
        assert_eq!(note["kek_id"], kek_id.as_str(), "{note}");
        assert_eq!(note["retired_at_ms"].is_null(), *current, "{note}");
    }
}

/// A `rotate` held up as it writes its notes, on a host that lists only the old
/// KEK, must not put back what a `rewrap` has moved since.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_rotation_does_not_undo_a_rewraps_notes() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    let bucket = store.faults();
    // Its first request under `meta/` reads the ownership record, and its
    // second the note of the first key.
    for wait in [0, 5] {
        bucket.fail(KeyMatch::Meta, FailPoint::Stall(Duration::from_secs(wait)));
    }
    let config = store.config.clone();
    let rotating = tokio::spawn(async move {
        reef_store::rotate_key(&config, Some(bucket), &SystemClock, false).await
    });
    until("the key is rotated", async || {
        signing_keys(&store).await.len() == 2
    })
    .await;
    sleep(Duration::from_secs(1)).await;
    let dir = tempfile::tempdir().unwrap();
    let next = dir.path().join("next");
    std::fs::write(&next, [7_u8; 32]).unwrap();
    store.config.signing.kek_files.insert(0, next);
    reef_store::rewrap_keys(&store.config, None).await.unwrap();
    assert!(!rotating.is_finished(), "the rotation was not held up");

    rotating.await.unwrap().unwrap();

    for (key_id, kek_id, _) in signing_keys(&store).await {
        assert_eq!(key_note(&store, &key_id).await["kek_id"], kek_id.as_str());
    }
}

/// Whoever holds the bucket's credential can write a note. The store goes on
/// serving, and no note brings a token or a key back.
#[tokio::test(flavor = "multi_thread")]
async fn a_false_or_damaged_note_does_not_stop_the_store() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (keeper, _) = new_token(&store.config, "read");
    let (accused, accused_id) = new_token(&store.config, "read");
    let (gone, gone_id) = new_token(&store.config, "read");
    let revoked = reef_store(&store.config, &["token", "revoke", &gone_id]);
    assert!(revoked.status.success(), "{}", stderr(&revoked));
    let current = signing_keys(&store).await[0].0.clone();
    put(&store, &format!("meta/kept/token/{gone_id}"), "  no note").await;
    put(&store, &format!("meta/kept/token/{accused_id}"), "").await;
    put(&store, "meta/kept/token/0000000000000000", "{}").await;
    put(&store, "meta/kept/token/no id", "{}").await;
    put(&store, &format!("meta/kept/key/{current}"), "not a note").await;
    // A page of names that sort first, so that the real ones are on the next.
    for filler in 1..=1000 {
        put(&store, &format!("meta/kept/token/{filler:016}"), "{}").await;
    }

    let served = Served::start(&store).await;
    let channel = served.connect().await.unwrap();

    client::store_info(&channel, &keeper).await.unwrap();
    for token in [&accused, &gone] {
        client::store_info(&channel, token).await.unwrap_err();
    }
    let note = key_note(&store, &current).await;
    assert!(note["retired_at_ms"].is_null(), "rewritten: {note}");
    drop(served);

    // A retirement that no rotation made is kept, and only said.
    let mut note = note;
    note["retired_at_ms"] = 1.into();
    put(
        &store,
        &format!("meta/kept/key/{current}"),
        &note.to_string(),
    )
    .await;
    let served = Served::start(&store).await;
    let channel = served.connect().await.unwrap();
    client::store_info(&channel, &keeper).await.unwrap();
    assert_eq!(key_note(&store, &current).await["retired_at_ms"], 1);
}

/// A replica that cannot tell which tokens were revoked serves none.
#[tokio::test(flavor = "multi_thread")]
async fn a_replica_that_cannot_list_the_notes_does_not_start() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let bucket = store.faults();
    for _ in 0..3 {
        bucket.fail(KeyMatch::Meta, FailPoint::List);
    }

    let refused = Store::open_with(&store.config, bucket, Arc::new(SystemClock), BY_HAND).await;

    let refused = refused.map(drop).unwrap_err();
    assert!(matches!(refused, StartError::Bucket(_)), "{refused:?}");
}

/// A replica acts under no record that calls its bucket otherwise, so one
/// whose files are swapped for a copy stops writing.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_replica_loses_its_lease_to_another_buckets_record() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let owner = store.owner().await;
    let mut record = store.record().await;
    record["home"] = "files.internal/another/".into();
    put(&store, "meta/owner", &record.to_string()).await;

    assert!(owner.hooks().poll().await);

    assert!(!owner.hooks().is_owner_valid());
    assert_eq!(owner.hooks().beat().await, "not_owner");
    let refused = owner
        .create_repository(&CALLER, create_request("one"))
        .await;
    assert_eq!(cause(&refused.unwrap_err()), "not_owner");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_address_for_one_bucket_is_refused_until_it_is_named() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let mut other = store.config.clone();
    other.bucket.endpoint = other.bucket.endpoint.replace("127.0.0.1", "localhost");
    assert_ne!(other.bucket.endpoint, store.config.bucket.endpoint);
    let open = async |config: &Config| {
        Store::open_with(config, store.s3.clone(), Arc::new(SystemClock), BY_HAND).await
    };

    let refused = open(&other).await.map(drop).unwrap_err();

    assert_eq!(refused.exit_code(), 2);
    let said = refused.to_string();
    assert!(said.contains("set bucket.instance = "), "{said}");
    other.bucket.instance = store.record().await["home"].as_str().map(str::to_owned);
    let replica = open(&other).await.unwrap();
    assert_eq!(replica.hooks().beat().await, "advanced");
    assert!(replica.hooks().is_owner_valid());
}

/// An older build wrote no `home`. The first start with this build takes the
/// record as it is, and its beat names the bucket.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_of_an_older_build_is_given_its_home() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let mut record = store.record().await;
    let home = record
        .as_object_mut()
        .unwrap()
        .remove("home")
        .expect("a home");
    put(&store, "meta/owner", &record.to_string()).await;

    let owner = store.owner().await;

    assert!(owner.hooks().is_owner_valid());
    assert_eq!(store.record().await["home"], home);
}
