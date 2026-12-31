//! What a restore of the database, and a copy of the bucket, must not do
//! (R4.18, ADR 0129's amendment of 2026-12-31).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

use std::io::{Read as _, Write};
use std::ops::Range;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hyper::body::Bytes;
use reef_api::error::STORE_TOKEN_INVALID;
use reef_store::bucket::fault::{FailPoint, FaultBucket, KeyMatch};
use reef_store::bucket::{Bucket, BucketError, Condition, Key, List, ListPage, Put, S3Bucket};
use reef_store::clock::SystemClock;
use reef_store::config::Config;
use reef_store::testing::{Knobs, Timings};
use reef_store::{Seams, Server, ServerHandle, StartError, Store};
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};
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

/// Copies every object under `store`'s prefix to where `copy` names.
async fn copy_files(store: &TestStore, copy: &Config) {
    let from = &store.config.bucket.prefix;
    let into = S3Bucket::new(&copy.bucket).unwrap();
    for key in keys_under(store, from).await {
        let to = format!("{}{}", copy.bucket.prefix, &key[from.len()..]);
        let (body, _) = store
            .s3
            .get(&Key::new(key).unwrap(), None)
            .await
            .unwrap()
            .unwrap();
        into.put(&Key::new(to).unwrap(), body, Condition::None)
            .await
            .unwrap();
    }
}

/// A copy of `store`'s files under another prefix, and the configuration that
/// names it.
async fn copy_of_the_files(store: &TestStore) -> Config {
    let mut copy = store.config.clone();
    let from = &store.config.bucket.prefix;
    copy.bucket.prefix = format!("{}-copy/", from.trim_end_matches('/'));
    copy_files(store, &copy).await;
    copy
}

/// A copy of `store`'s files in a bucket of another name, under the same
/// prefix, and the configuration that names it.
async fn copy_to_another_bucket(store: &TestStore) -> Config {
    let mut copy = store.config.clone();
    copy.bucket.name = format!("{}-copy", store.config.bucket.name);
    let read = |file: &std::path::Path| std::fs::read_to_string(file).unwrap();
    let credentials = format!(
        "{}:{}",
        read(&copy.bucket.access_key_id_file),
        read(&copy.bucket.secret_access_key_file)
    );
    // The store's client makes no bucket. One that is there already will do.
    let made = Command::new("curl")
        .args(["-sS", "-X", "PUT", "--aws-sigv4", "aws:amz:us-east-1:s3"])
        .args(["--user", &credentials])
        .arg(format!("{}/{}", copy.bucket.endpoint, copy.bucket.name))
        .output()
        .unwrap();
    assert!(made.status.success(), "{}", stderr(&made));
    copy_files(store, &copy).await;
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
/// would leave the real ones without what the database names. A name for the
/// bucket's address leaves the copy told apart.
#[tokio::test(flavor = "multi_thread")]
async fn serve_refuses_a_copy_of_the_stores_files() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::new(&services).await;
    store.config.bucket.instance = Some("store-files".to_owned());
    store.init().await;
    // The store runs, and its heartbeat writes the record that is copied.
    let running = Served::start(&store).await;
    let (_, id) = new_token(&store.config, "read");
    let under_another_prefix = copy_of_the_files(&store).await;
    let in_another_bucket = copy_to_another_bucket(&store).await;

    for copy in [&under_another_prefix, &in_another_bucket] {
        let (code, said) = serve_exits(copy).await;

        assert_eq!(code, Some(2), "{said}");
        assert!(said.contains("a copy of the store's files"), "{said}");
        assert!(!said.contains("set bucket.instance"), "{said}");
        for config in [&store.config, copy] {
            let name = format!(
                "store-files/{}/{}",
                config.bucket.name, config.bucket.prefix
            );
            assert!(said.contains(&name), "{said}");
        }
        for command in [&["init"][..], &["token", "revoke", &id]] {
            let refused = reef_store(copy, command);
            assert!(!refused.status.success(), "{command:?}");
            assert!(
                stderr(&refused).contains("a copy of the store's files"),
                "{command:?}: {}",
                stderr(&refused)
            );
        }
    }
    let under = format!("{}meta/kept/token/", under_another_prefix.bucket.prefix);
    assert_eq!(keys_under(&store, &under).await, Vec::<String>::new());

    // To move the store to the copy on purpose, as docs/store-server.md says:
    // stop every replica, and take `home` out of the copied record.
    drop(running);
    let prefix = under_another_prefix.bucket.prefix.clone();
    let at = Key::new(format!("{prefix}meta/owner")).unwrap();
    let (body, _) = store.s3.get(&at, None).await.unwrap().unwrap();
    let mut record: serde_json::Value = serde_json::from_slice(&body).unwrap();
    record
        .as_object_mut()
        .unwrap()
        .remove("home")
        .expect("a home");
    let body = Bytes::from(record.to_string());
    store.s3.put(&at, body, Condition::None).await.unwrap();
    store.s3.delete(&store.key("meta/owner")).await.unwrap();
    // A replica left on the old place gets no lease there.
    let left = Store::open_with(
        &store.config,
        store.s3.clone(),
        Arc::new(SystemClock),
        BY_HAND,
    );
    let left = left.await.unwrap();
    assert_eq!(left.hooks().beat().await, "not_owner");
    assert!(!left.hooks().is_owner_valid());
    drop(left);

    let _moved = Served::on(&under_another_prefix).await;

    let name = format!("store-files/{}/{prefix}", store.config.bucket.name);
    until("the record names the new place", async || {
        let (body, _) = store.s3.get(&at, None).await.unwrap().unwrap();
        let record: serde_json::Value = serde_json::from_slice(&body).unwrap();
        record["home"] == name.as_str()
    })
    .await;
}

/// The lines a current-thread test logs, the replica's own among them.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Log {
    fn collect(&self) -> tracing::subscriber::DefaultGuard {
        let into = self.clone();
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_ansi(false)
                .with_writer(move || into.clone())
                .finish(),
        )
    }

    fn says(&self, text: &str) -> bool {
        String::from_utf8_lossy(&self.0.lock().unwrap()).contains(text)
    }
}

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What the bucket does with the requests a [`Gate`] is for.
#[derive(Clone, Copy, PartialEq)]
enum Pass {
    /// Holds them until this changes.
    Held,
    Refused,
    Taken,
}

/// Which requests about the notes of tokens a [`Gate`] is for.
#[derive(Clone, Copy, PartialEq)]
enum Request {
    Put,
    List,
}

/// A bucket that holds or refuses one kind of request about the notes of
/// tokens, and passes all else.
struct Gate {
    inner: Arc<S3Bucket>,
    of: Request,
    /// Only those for a key that ends so; empty for every one.
    only: String,
    pass: watch::Receiver<Pass>,
    refusals: AtomicUsize,
}

impl Gate {
    fn new(store: &TestStore, of: Request, now: Pass) -> (watch::Sender<Pass>, Arc<Self>) {
        Self::for_key(store, of, now, "")
    }

    fn for_key(
        store: &TestStore,
        of: Request,
        now: Pass,
        only: &str,
    ) -> (watch::Sender<Pass>, Arc<Self>) {
        let (says, pass) = watch::channel(now);
        let gate = Self {
            inner: store.s3.clone(),
            of,
            only: only.to_owned(),
            pass,
            refusals: AtomicUsize::new(0),
        };
        (says, Arc::new(gate))
    }

    async fn through(&self, request: Request, key: &str) -> Result<(), BucketError> {
        if request != self.of || !key.contains("meta/kept/token/") || !key.ends_with(&self.only) {
            return Ok(());
        }
        let mut pass = self.pass.clone();
        let now = *pass.wait_for(|pass| *pass != Pass::Held).await.unwrap();
        match now {
            Pass::Refused => {
                self.refusals.fetch_add(1, Ordering::Relaxed);
                Err(BucketError::Transport("refused by the test".to_owned()))
            }
            Pass::Held | Pass::Taken => Ok(()),
        }
    }
}

#[async_trait]
impl Bucket for Gate {
    async fn put(&self, key: &Key, bytes: Bytes, condition: Condition) -> Result<Put, BucketError> {
        self.through(Request::Put, key.as_str()).await?;
        self.inner.put(key, bytes, condition).await
    }

    async fn get(
        &self,
        key: &Key,
        range: Option<Range<u64>>,
    ) -> Result<Option<(Bytes, String)>, BucketError> {
        self.inner.get(key, range).await
    }

    async fn head(&self, key: &Key) -> Result<Option<u64>, BucketError> {
        self.inner.head(key).await
    }

    async fn delete(&self, key: &Key) -> Result<(), BucketError> {
        self.inner.delete(key).await
    }

    async fn list(&self, request: &List<'_>) -> Result<ListPage, BucketError> {
        self.through(Request::List, request.prefix).await?;
        self.inner.list(request).await
    }
}

/// Revokes the token `id` with the bucket away, so that no note is written.
fn revoke_without_a_note(store: &TestStore, id: &str) {
    let mut away = store.config.clone();
    "http://127.0.0.1:1".clone_into(&mut away.bucket.endpoint);
    let revoked = reef_store(&away, &["token", "revoke", id]);
    assert_eq!(revoked.status.code(), Some(1), "{}", stderr(&revoked));
}

/// Shuts the role `role` out of its database, and ends its sessions.
async fn shut_out(superuser: &tokio_postgres::Client, role: &str) {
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
}

/// A role of its own for replicas to log in as, so that a test can shut them
/// out and nobody else, and the configuration that does.
async fn replica_role(store: &TestStore, superuser: &tokio_postgres::Client) -> (String, Config) {
    let owner = store.name();
    let role = format!("{owner}_replica");
    superuser
        .batch_execute(&format!(
            "CREATE ROLE {role} LOGIN PASSWORD '{password}' IN ROLE {owner};
             ALTER ROLE {role} SET role = {owner}",
            password =
                std::fs::read_to_string(store.config.database.password_file.as_ref().unwrap())
                    .unwrap()
        ))
        .await
        .unwrap();
    let mut config = store.config.clone();
    config.database.url = config
        .database
        .url
        .replace(&format!("user={owner} "), &format!("user={role} "));
    assert_ne!(config.database.url, store.config.database.url);
    (role, config)
}

/// A store that has revocations with no notes, as an older one has, serves
/// while it writes them. Until they are in, it refuses those tokens all the
/// same and says that a restore would still undo them.
#[tokio::test]
async fn a_replica_serves_while_it_writes_the_notes_it_lacks() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (keeper, _) = new_token(&store.config, "read");
    let (leaver, leaver_id) = new_token(&store.config, "read");
    let (_, expired) = new_token(&store.config, "read");
    for id in [&leaver_id, &expired] {
        revoke_without_a_note(&store, id);
    }
    store
        .sql()
        .await
        .execute(
            "UPDATE tokens SET expires_at = now() - interval '1 hour' WHERE token_id = $1",
            &[&expired],
        )
        .await
        .unwrap();
    let log = Log::default();
    let _collecting = log.collect();
    let (bucket_takes, gate) = Gate::new(&store, Request::Put, Pass::Held);
    let mut seams = Seams::default();
    seams.bucket = Some(gate);

    let started = timeout(Duration::from_secs(8), Server::start(&store.config, seams)).await;

    let server = started.expect("the start waits for the notes").unwrap();
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();
    client::store_info(&channel, &keeper).await.unwrap();
    client::store_info(&channel, &leaver).await.unwrap_err();
    until("what is missing is said", async || {
        log.says("no note in the bucket yet")
    })
    .await;
    bucket_takes.send(Pass::Refused).unwrap();
    until("the failure is said", async || {
        log.says("revocations still have no note token_count=1") && log.says("trying again in")
    })
    .await;
    assert!(!log.says("every revocation made before"));

    bucket_takes.send(Pass::Taken).unwrap();

    until("the gap is said to be closed", async || {
        log.says("every revocation made before")
    })
    .await;
    let noted = notes(&store).await;
    assert!(noted.contains(&format!("token/{leaver_id}")), "{noted:?}");
    assert!(!noted.contains(&format!("token/{expired}")), "{noted:?}");
}

/// Revoked tokens with no notes, `count` of them, the first the oldest.
async fn revocations_without_notes(store: &TestStore, count: u32) {
    store
        .as_the_store()
        .await
        .batch_execute(&format!(
            "INSERT INTO tokens (token_id, secret_digest, scope, label, created_at, revoked_at)
             SELECT lpad(to_hex(n), 16, '0'), sha256(int4send(n)), 'read', 'old',
                    now() + make_interval(secs => n), now()
             FROM generate_series(1, {count}) n"
        ))
        .await
        .unwrap();
}

/// A bucket that takes no note is sent a few in each try, not all of them,
/// and no line is logged for each.
#[tokio::test]
async fn a_bucket_that_takes_no_note_is_not_sent_them_all() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    revocations_without_notes(&store, 200).await;
    let log = Log::default();
    let _collecting = log.collect();
    let (_bucket_takes, gate) = Gate::new(&store, Request::Put, Pass::Refused);
    let mut seams = Seams::default();
    seams.bucket = Some(gate.clone());
    let _server = Server::start(&store.config, seams).await.unwrap();

    until("the third try has failed", async || {
        log.says("trying again in 4 s")
    })
    .await;

    // A try ends at its 16th failure, with at most 15 more on the way.
    let sent = gate.refusals.load(Ordering::Relaxed);
    assert!(
        (48..=3 * 31).contains(&sent),
        "{sent} requests in three tries"
    );
    assert!(log.says("revocations still have no note token_count=200"));
    assert!(
        !log.says("bucket request failed"),
        "a line for each attempt"
    );
}

/// A note that the bucket refuses for good holds up no other: not the later
/// tokens', and not the signing key's.
#[tokio::test]
async fn one_refused_note_holds_up_no_other() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    // More than are written at once, the refused one the oldest.
    revocations_without_notes(&store, 40).await;
    let oldest = format!("{:016x}", 1);
    let log = Log::default();
    let _collecting = log.collect();
    let (bucket_takes, gate) = Gate::for_key(&store, Request::Put, Pass::Refused, &oldest);
    let mut seams = Seams::default();
    seams.bucket = Some(gate);
    let _server = Server::start(&store.config, seams).await.unwrap();

    until("every other note is written", async || {
        let noted = notes(&store).await;
        let tokens = noted.iter().filter(|name| name.starts_with("token/"));
        tokens.count() == 39 && noted.iter().any(|name| name.starts_with("key/"))
    })
    .await;
    until("the one that is left is said", async || {
        log.says("revocations still have no note token_count=1")
    })
    .await;
    assert!(!log.says("every revocation made before"));

    bucket_takes.send(Pass::Taken).unwrap();

    until("the last one is written", async || {
        log.says("every revocation made before")
    })
    .await;
    assert!(notes(&store).await.contains(&format!("token/{oldest}")));
}

/// A replica that stops owning the bucket with notes still missing writes the
/// rest once it owns it again.
#[tokio::test]
async fn the_rest_of_the_notes_is_written_once_the_bucket_is_owned_again() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (_, id) = new_token(&store.config, "read");
    revoke_without_a_note(&store, &id);
    let log = Log::default();
    let _collecting = log.collect();
    let (bucket_takes, gate) = Gate::new(&store, Request::Put, Pass::Refused);
    let mut seams = Seams::default();
    seams.bucket = Some(gate);
    let _server = Server::start(&store.config, seams).await.unwrap();
    until("a try fails", async || log.says("trying again in")).await;
    let ours = store.record().await;
    let mut theirs = ours.clone();
    theirs["home"] = "files.internal:443/another/".into();
    put(&store, "meta/owner", &theirs.to_string()).await;
    until("the bucket is not owned", async || {
        log.says("no note is written")
    })
    .await;

    put(&store, "meta/owner", &ours.to_string()).await;
    bucket_takes.send(Pass::Taken).unwrap();

    until("the rest is written", async || {
        notes(&store).await.contains(&format!("token/{id}"))
    })
    .await;
}

/// A command that revokes while the notes are written, and cannot write its
/// own, leaves a note that the replica writes before it says none is missing.
#[tokio::test]
async fn a_revocation_made_while_notes_are_written_is_not_left_out() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let (_, before) = new_token(&store.config, "read");
    let (_, meanwhile) = new_token(&store.config, "read");
    revoke_without_a_note(&store, &before);
    let log = Log::default();
    let _collecting = log.collect();
    let (bucket_takes, gate) = Gate::new(&store, Request::Put, Pass::Held);
    let mut seams = Seams::default();
    seams.bucket = Some(gate);
    let _server = Server::start(&store.config, seams).await.unwrap();
    until("the notes are being written", async || {
        log.says("no note in the bucket yet")
    })
    .await;

    revoke_without_a_note(&store, &meanwhile);
    bucket_takes.send(Pass::Taken).unwrap();

    until("the gap is said to be closed", async || {
        log.says("every revocation made before")
    })
    .await;
    let noted = notes(&store).await;
    for id in [before, meanwhile] {
        assert!(noted.contains(&format!("token/{id}")), "{noted:?}");
    }
}

/// While the tokens stay unread the log names what keeps them so, also when
/// that changes.
#[tokio::test]
async fn a_replica_that_refuses_every_call_says_each_reason_for_it() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let superuser = store.sql().await;
    let (role, config) = replica_role(&store, &superuser).await;
    let log = Log::default();
    let _collecting = log.collect();
    let (bucket_lists, gate) = Gate::new(&store, Request::List, Pass::Taken);
    let replica = Running::start(&config, gate).await;

    shut_out(&superuser, &role).await;
    until("the database is named", async || {
        log.says("the tokens could not be read again")
    })
    .await;
    assert!(!log.says("could not be listed"));
    bucket_lists.send(Pass::Refused).unwrap();
    until("the list is named", async || {
        log.says("the notes of revoked tokens could not be listed")
    })
    .await;
    // The next list is held until the notices are back, so the read that
    // follows it was begun without them and is dropped.
    bucket_lists.send(Pass::Held).unwrap();
    sleep(Duration::from_secs(2)).await;
    superuser
        .batch_execute(&format!("ALTER ROLE {role} LOGIN"))
        .await
        .unwrap();
    sleep(Duration::from_secs(3)).await;
    bucket_lists.send(Pass::Taken).unwrap();

    until("the dropped read is named", async || {
        log.says("changed under the read")
    })
    .await;
    until("the tokens are read", async || {
        log.says("the tokens are read again")
    })
    .await;
    replica.server.shutdown().await;
    drop(superuser);
    let admin = store.admin().await;
    admin
        .batch_execute(&format!(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = '{role}';
             DROP ROLE {role}"
        ))
        .await
        .unwrap();
}

/// A `rewrap` that could not rewrite the notes leaves them under the old KEK.
/// A replica that no longer lists it rewrites them.
#[tokio::test(flavor = "multi_thread")]
async fn a_replica_moves_the_notes_off_a_kek_that_is_gone() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    reef_store::rotate_key(&store.config, None, &SystemClock, false)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let next = dir.path().join("next");
    std::fs::write(&next, [7_u8; 32]).unwrap();
    store.config.signing.kek_files.insert(0, next.clone());
    let bucket = takes_no_note(&store);
    unnoted(reef_store::rewrap_keys(&store.config, Some(bucket)).await);
    store.config.signing.kek_files = vec![next];

    let served = Served::start(&store).await;

    // No token was revoked, and the line is said all the same.
    served
        .logs("nothing is missing", |event| {
            let message = event["message"].as_str().unwrap_or_default();
            message.starts_with("every revocation made before")
        })
        .await;
    for (key_id, kek_id, _) in signing_keys(&store).await {
        until("the note is moved", async || {
            key_note(&store, &key_id).await["kek_id"] == kek_id.as_str()
        })
        .await;
    }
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
    let refusing = |event: &serde_json::Value| {
        let message = event["message"].as_str().unwrap_or_default();
        message.starts_with("refusing tokens that were revoked") && message.contains(&leaver_id)
    };
    recovered.logs("the refused token", refusing).await;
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
    // That the replicas are shut out is after the restore point, so the
    // recovery lets them in.
    let (role, config) = replica_role(&at.store, &at.superuser().await).await;
    let listing = Running::start(&config, at.store.s3.clone()).await;
    let faults = at.store.faults();
    let unlisting = Running::start(&config, faults.clone()).await;
    for replica in [&listing, &unlisting] {
        client::store_info(&replica.channel, &at.leaver)
            .await
            .unwrap();
    }
    at.mark_the_point().await;
    shut_out(&at.superuser().await, &role).await;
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

    let _served = Served::start(&store).await;

    until("the replica writes the note", async || {
        notes(&store).await.contains(&format!("token/{second}"))
    })
    .await;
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

    for said in [unnoted(revoked), unnoted(rotated), unnoted(rewrapped)] {
        assert!(said.contains("names another database"), "{said}");
    }
    let replica = Served::on(&scratch).await;
    replica
        .logs("the copy writes no note", |event| {
            let message = event["message"].as_str().unwrap_or_default();
            message.starts_with("no note is written")
        })
        .await;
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

    let bucket = takes_no_note(&store);
    let failed = reef_store::rotate_key(&store.config, Some(bucket), &SystemClock, false).await;
    let said = unnoted(failed);
    assert!(said.contains("which would rotate once more"), "{said}");
    let keys = signing_keys(&store).await;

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
    until("the damaged note is rewritten", async || {
        let body = store.object(&format!("meta/kept/key/{current}")).await;
        serde_json::from_slice::<serde_json::Value>(&body.unwrap()).is_ok()
    })
    .await;
    let note = key_note(&store, &current).await;
    assert!(note["retired_at_ms"].is_null(), "{note}");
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
    served
        .logs("the retirement is said", |event| {
            let message = event["message"].as_str().unwrap_or_default();
            message.contains("was retired")
        })
        .await;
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
    // The advice, followed to the letter.
    let address = store.config.bucket.endpoint.trim_start_matches("http://");
    let advised = format!("set bucket.instance = \"{address}\"");
    assert!(said.contains(&advised), "{said}");
    other.bucket.instance = Some(address.to_owned());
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
