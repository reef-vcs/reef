//! `reef-store migrate`, `init` and `key` (ADR 0129 decisions 3, 8 and 11).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use reef_api::store::auth::{Scope, ScopeAuthorizer};
use reef_store::bucket::fault::{FailPoint, KeyMatch};
use reef_store::bucket::{Bucket, ProbeError};
use reef_store::clock::SystemClock;
use reef_store::config::{Config, ListenConfig, OpsConfig};
use reef_store::testing::Timings;
use reef_store::{Seams, Server, StartError, Store, TlsError};
use tokio::time::{sleep, timeout};

use crate::support::TestServices;
use crate::support::client;
use crate::support::postgres::{OLD, Servers, session};
use crate::support::serve::Served;
use crate::support::store::{TestStore, caller, until};

mod support;

/// The binary, on `store`'s configuration.
fn reef_store(store: &TestStore, command: &[&str]) -> Output {
    reef_store_with(store, command, &[])
}

/// The same, with `env` set and no other logging variable.
fn reef_store_with(store: &TestStore, command: &[&str], env: &[(&str, &str)]) -> Output {
    let file = store.config_file();
    Command::new(env!("CARGO_BIN_EXE_reef-store"))
        .arg("--config")
        .arg(&file)
        .args(command)
        .env_remove("RUST_LOG")
        .env_remove("REEF_LOG")
        .env_remove("REEF_LOG_FORMAT")
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

/// A KEK file that is none the store has sealed under.
fn another_kek(dir: &Path, name: &str, byte: u8) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, [byte; 32]).unwrap();
    path
}

/// Every signing key: its id, its KEK's id and whether it is current.
async fn signing_keys(store: &TestStore) -> Vec<(String, String, bool)> {
    store
        .sql()
        .await
        .query(
            "SELECT key_id, kek_id, retired_at IS NULL FROM signing_keys ORDER BY created_at",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_newer_database_is_refused() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    store
        .sql()
        .await
        .batch_execute("INSERT INTO schema_migrations VALUES (99, '0099_later', 'x', now())")
        .await
        .unwrap();

    let refused = reef_store(&store, &["migrate"]);

    let keys = signing_keys(&store).await;
    for command in [&["key", "rotate"], &["key", "rewrap"]] {
        let refused_too = reef_store(&store, command);
        assert_eq!(refused_too.status.code(), Some(1), "{command:?}");
        assert!(
            stderr(&refused_too).contains("newer than this reef-store"),
            "{command:?}: {}",
            stderr(&refused_too)
        );
    }
    assert_eq!(signing_keys(&store).await, keys);
    assert_eq!(refused.status.code(), Some(1), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("newer than this reef-store"),
        "{}",
        stderr(&refused)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rotate_needs_the_current_key_unless_its_kek_is_lost() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    let dir = tempfile::tempdir().unwrap();
    let right = store.config.signing.kek_files.clone();
    let wrong = another_kek(dir.path(), "wrong", 7);
    let before = signing_keys(&store).await;
    store.config.signing.kek_files = vec![wrong.clone()];

    let refused = reef_store(&store, &["key", "rotate"]);

    assert_eq!(refused.status.code(), Some(2), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("--lost-kek"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(signing_keys(&store).await, before);
    store.config.signing.kek_files = right;
    store.replica().await;

    store.config.signing.kek_files = vec![wrong.clone()];
    let rotated = reef_store(&store, &["key", "rotate", "--lost-kek"]);
    assert!(rotated.status.success(), "{}", stderr(&rotated));
    store.replica().await;

    // The first key's KEK is gone; the second's is being replaced.
    let both = signing_keys(&store).await;
    store.config.signing.kek_files = vec![another_kek(dir.path(), "new", 9), wrong];
    let rewrapped = reef_store(&store, &["key", "rewrap"]);

    assert_eq!(rewrapped.status.code(), Some(2), "{}", stderr(&rewrapped));
    let (lost, current) = (&both[0], &both[1]);
    assert!(
        stderr(&rewrapped).contains(&lost.0),
        "{}",
        stderr(&rewrapped)
    );
    let after = signing_keys(&store).await;
    assert_eq!(after[0], *lost);
    assert_ne!(after[1].1, current.1, "the current key was not resealed");
}

#[tokio::test(flavor = "multi_thread")]
async fn init_creates_a_kek_only_for_a_new_store() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut first = TestStore::start(&services).await;
    let dir = tempfile::tempdir().unwrap();
    let absent = dir.path().join("kek");

    // A second host, whose KEK has not been copied to it yet.
    let own = std::mem::replace(&mut first.config.signing.kek_files, vec![absent.clone()]);
    let refused = reef_store(&first, &["init", "--create-kek"]);
    assert_eq!(refused.status.code(), Some(1), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("already initialized"),
        "{}",
        stderr(&refused)
    );
    assert!(!absent.exists(), "a KEK that seals nothing was left behind");
    first.config.signing.kek_files = own;

    // Another database on the first store's prefix.
    let mut second = TestStore::new(&services).await;
    second
        .config
        .bucket
        .prefix
        .clone_from(&first.config.bucket.prefix);
    second.config.signing.kek_files = vec![absent.clone()];
    let refused = reef_store(&second, &["init", "--create-kek"]);
    assert_eq!(refused.status.code(), Some(2), "{}", stderr(&refused));
    assert!(!absent.exists(), "a KEK that seals nothing was left behind");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_commands_log_as_reef_log_says_and_audit_their_writes() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let audited = |output: &Output, method: &str| {
        stderr(output).lines().any(|line| {
            serde_json::from_str::<serde_json::Value>(line).is_ok_and(|event| {
                event["target"] == "reef_store::audit" && event["method"] == method
            })
        })
    };

    // Not a terminal, so JSON.
    let rotated = reef_store(&store, &["key", "rotate"]);
    assert!(audited(&rotated, "key rotate"), "{}", stderr(&rotated));
    let rewrapped = reef_store(&store, &["key", "rewrap"]);
    assert!(audited(&rewrapped, "key rewrap"), "{}", stderr(&rewrapped));

    let quiet = reef_store_with(&store, &["key", "rotate"], &[("REEF_LOG", "warn")]);
    assert!(quiet.status.success());
    assert_eq!(stderr(&quiet), "");
    let pretty = reef_store_with(&store, &["key", "rotate"], &[("REEF_LOG_FORMAT", "pretty")]);
    assert!(
        stderr(&pretty).contains("key rotate"),
        "{}",
        stderr(&pretty)
    );
    assert!(!stderr(&pretty).starts_with('{'), "{}", stderr(&pretty));
    let unknown = reef_store_with(&store, &["migrate"], &[("REEF_LOG_FORMAT", "yaml")]);
    assert_eq!(unknown.status.code(), Some(2), "{}", stderr(&unknown));

    // Nothing to apply, and no notice from Postgres about what is there.
    for command in [&["migrate"], &["init"]] {
        let again = reef_store(&store, command);
        assert!(
            !stderr(&again).contains("already exists"),
            "{command:?}: {}",
            stderr(&again)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edited_migration_is_refused() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    store
        .sql()
        .await
        .batch_execute("UPDATE schema_migrations SET digest = 'another' WHERE version = 1")
        .await
        .unwrap();

    let refused = reef_store(&store, &["migrate"]);

    assert_eq!(refused.status.code(), Some(1), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("differs from this build's"),
        "{}",
        stderr(&refused)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn two_replicas_migrate_once() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::new(&services).await;

    let (first, second) = tokio::join!(
        reef_store::migrate(&store.config, &SystemClock),
        reef_store::migrate(&store.config, &SystemClock),
    );

    assert_eq!(first.unwrap() + second.unwrap(), 1);
    let applied = store
        .sql()
        .await
        .query_one("SELECT count(*) FROM schema_migrations", &[])
        .await
        .unwrap();
    assert_eq!(applied.get::<_, i64>(0), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn rotate_retires_then_inserts_and_reports_the_new_key() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let sql = store.sql().await;
    let keys = "SELECT key_id, retired_at IS NULL FROM signing_keys ORDER BY created_at";
    let first: String = sql.query_one(keys, &[]).await.unwrap().get(0);

    let rotated = reef_store(&store, &["key", "rotate"]);

    assert!(rotated.status.success(), "{}", stderr(&rotated));
    let found: Vec<(String, bool)> = sql
        .query(keys, &[])
        .await
        .unwrap()
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(found[0], (first, false));
    assert!(found[1].1, "{found:?}");
    let answer = String::from_utf8_lossy(&rotated.stdout);
    assert_eq!(
        answer.trim(),
        format!("the signing key is now {}", found[1].0)
    );
}

/// Neither the PEM nor the DER of a private key is in any row of any table.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_dump_holds_no_plaintext_key() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    reef_store::rotate_key(&store.config, &SystemClock, false)
        .await
        .unwrap();
    // Which writes the TLS identity.
    Server::start(&store.config, Seams::default())
        .await
        .unwrap()
        .shutdown()
        .await;
    let sql = store.sql().await;
    assert_eq!(
        sql.query_one("SELECT count(*) FROM tls_identity", &[])
            .await
            .unwrap()
            .get::<_, i64>(0),
        1
    );
    let tables = sql
        .query(
            "SELECT tablename::text FROM pg_tables WHERE schemaname = 'public'",
            &[],
        )
        .await
        .unwrap();

    let mut dump = String::new();
    for table in &tables {
        let table: String = table.get(0);
        for row in sql
            .query(&format!("SELECT t::text FROM {table} t"), &[])
            .await
            .unwrap()
        {
            dump.push_str(row.get(0));
            dump.push('\n');
        }
    }

    let hex = |bytes: &[u8]| {
        bytes.iter().fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
    };
    // How every ed25519 PKCS#8 document starts.
    let der = "302e020100300506032b6570";
    assert!(!dump.contains("PRIVATE KEY"));
    assert!(!dump.contains(&hex(b"PRIVATE KEY")));
    assert!(!dump.contains(der));
    // The dump is of the keys: both rows' ids are in it.
    let ids = sql
        .query("SELECT key_id FROM signing_keys", &[])
        .await
        .unwrap();
    assert_eq!(ids.len(), 2);
    assert!(ids.iter().all(|row| dump.contains(row.get::<_, &str>(0))));
}

#[tokio::test(flavor = "multi_thread")]
async fn init_creates_the_ownership_record() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::new(&services).await;

    let made = reef_store(&store, &["init", "--create-kek"]);

    assert!(made.status.success(), "{}", stderr(&made));
    let sql = store.sql().await;
    let database = sql
        .query_one(
            "SELECT encode(store_id, 'hex'), encode(owner_id, 'hex'), owner_generation,
                    encode(owner_write_id, 'hex'),
                    (SELECT system_identifier::text FROM pg_control_system()),
                    (SELECT oid::bigint FROM pg_database WHERE datname = current_database())
             FROM store_meta",
            &[],
        )
        .await
        .unwrap();
    let record = store.record().await;
    assert_eq!(record["store_id"], database.get::<_, String>(0).as_str());
    assert_eq!(record["owner_id"], database.get::<_, String>(1).as_str());
    assert_eq!(record["generation"], 1);
    assert_eq!(database.get::<_, i64>(2), 1);
    assert_eq!(record["write_id"], database.get::<_, String>(3).as_str());
    let identity = &record["identity"];
    assert_eq!(
        identity["system_identifier"].to_string(),
        database.get::<_, String>(4)
    );
    assert_eq!(identity["database_oid"], database.get::<_, i64>(5));
    let instance = identity["instance"].as_str().unwrap();
    assert!(instance.ends_with(store.name()), "{instance}");
    let marker: serde_json::Value =
        serde_json::from_slice(&store.object("meta/epoch").await.expect("a marker")).unwrap();
    assert_eq!(marker["epoch"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn init_refuses_an_existing_record() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let record = store.object("meta/owner").await;

    let again = reef_store(&store, &["init"]);
    assert_eq!(again.status.code(), Some(1), "{}", stderr(&again));
    assert!(stderr(&again).contains("already"), "{}", stderr(&again));

    // A second database, pointed at the same prefix.
    let mut other = TestStore::new(&services).await;
    other
        .config
        .bucket
        .prefix
        .clone_from(&store.config.bucket.prefix);
    let refused = reef_store(&other, &["init", "--create-kek"]);
    assert_eq!(refused.status.code(), Some(2), "{}", stderr(&refused));

    assert_eq!(store.object("meta/owner").await, record);
}

#[tokio::test(flavor = "multi_thread")]
async fn init_run_again_finishes_what_is_missing() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let sql = store.sql().await;
    let client = store.client();
    let record = store.record().await;

    // Stopped after the record's PUT, before the marker and the key.
    client.delete(&store.key("meta/epoch")).await.unwrap();
    sql.batch_execute("DELETE FROM signing_keys").await.unwrap();

    let mut elsewhere = store.config.clone();
    elsewhere.ownership.instance = Some("elsewhere".to_owned());
    let refused = reef_store::init(&elsewhere, store.s3.clone(), &SystemClock, false).await;
    assert!(
        matches!(refused, Err(StartError::OtherInstance { .. })),
        "{refused:?}"
    );

    store.init().await;

    assert_eq!(store.record().await, record);
    assert_eq!(store.generation().await, 1);
    assert!(store.object("meta/epoch").await.is_some());

    // Stopped before the record's PUT.
    client.delete(&store.key("meta/owner")).await.unwrap();
    client.delete(&store.key("meta/epoch")).await.unwrap();
    sql.batch_execute("DELETE FROM signing_keys").await.unwrap();

    store.init().await;

    let written = store.record().await;
    assert_eq!(written["write_id"], record["write_id"]);
    assert_eq!(written["owner_id"], record["owner_id"]);
    assert_eq!(store.generation().await, 1);
}

/// Until the first signing key is made, `init` has not finished, and only it
/// may make that key.
#[tokio::test(flavor = "multi_thread")]
async fn rotate_waits_for_init_to_finish() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    // As `init` leaves the store when it stops before the record's PUT.
    for key in ["meta/owner", "meta/epoch"] {
        store.client().delete(&store.key(key)).await.unwrap();
    }
    store
        .sql()
        .await
        .batch_execute("DELETE FROM signing_keys")
        .await
        .unwrap();

    let refused = reef_store(&store, &["key", "rotate"]);

    assert_eq!(refused.status.code(), Some(1), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("reef-store init"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(signing_keys(&store).await, []);
    let finished = reef_store(&store, &["init"]);
    assert!(finished.status.success(), "{}", stderr(&finished));
}

/// A beating replica holds the lock `init` takes. That is no reason to call a
/// finished store locked, and every reason not to finish an unfinished one.
#[tokio::test(flavor = "multi_thread")]
async fn init_beside_a_replica_says_whether_the_store_is_complete() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let replica = store.replica().await;
    assert_eq!(replica.hooks().beat().await, "advanced");

    let complete = reef_store::init(&store.config, store.s3.clone(), &SystemClock, false).await;
    assert!(
        matches!(complete, Err(StartError::AlreadyInitialized)),
        "{complete:?}"
    );

    store
        .client()
        .delete(&store.key("meta/epoch"))
        .await
        .unwrap();
    let incomplete = reef_store::init(&store.config, store.s3.clone(), &SystemClock, false).await;
    assert!(
        matches!(incomplete, Err(StartError::Locked)),
        "{incomplete:?}"
    );
    assert_eq!(store.object("meta/epoch").await, None);
}

/// A listing that omits the newest key would let the sweeps delete what a
/// write has just made.
#[tokio::test(flavor = "multi_thread")]
async fn init_refuses_a_bucket_without_read_after_write_listing() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::new(&services).await;
    let faults = store.faults();
    faults.fail(KeyMatch::Meta, FailPoint::ListStale);

    let refused =
        reef_store::init(&store.config, Arc::clone(&faults) as _, &SystemClock, true).await;

    let error = refused.expect_err("a stale listing");
    assert!(matches!(error, StartError::Probe(_)), "{error:?}");
    assert_eq!(error.exit_code(), 2);
    assert_eq!(store.object("meta/owner").await, None);
    let written = store
        .sql()
        .await
        .query_one("SELECT to_regclass('store_meta') IS NULL", &[])
        .await
        .unwrap();
    assert!(written.get::<_, bool>(0), "the probes come first");
}

#[tokio::test(flavor = "multi_thread")]
async fn init_and_a_replica_name_the_instance_the_record_holds() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::new(&services).await;
    store.config.ownership.instance = Some("first-name".to_owned());
    store.init().await;
    let mut renamed = store.config.clone();
    renamed.ownership.instance = Some("second-name".to_owned());
    let init = || reef_store::init(&renamed, store.s3.clone(), &SystemClock, false);
    let open = || {
        Store::open(
            &renamed,
            store.s3.clone(),
            Arc::new(SystemClock),
            Arc::new(ScopeAuthorizer),
        )
    };
    let names_both = |error: StartError| {
        let text = error.to_string();
        assert!(
            text.contains("first-name") && text.contains("second-name"),
            "{text}"
        );
        assert!(!text.contains("reef-store init"), "{text}");
        assert_eq!(error.exit_code(), 2);
    };

    // A finished store.
    names_both(init().await.expect_err("another instance"));

    // Stopped before the epoch marker and the first key.
    store
        .client()
        .delete(&store.key("meta/epoch"))
        .await
        .unwrap();
    store
        .sql()
        .await
        .batch_execute("DELETE FROM signing_keys")
        .await
        .unwrap();
    names_both(init().await.expect_err("another instance"));
    names_both(open().await.map(drop).expect_err("no signing key"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rotated_key_is_sealed_under_the_kek_that_opened_the_last() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    let dir = tempfile::tempdir().unwrap();
    let old = store.config.signing.kek_files.clone();
    let new = another_kek(dir.path(), "new", 9);
    // Partway through replacing a KEK: this host lists the new one first, and
    // the replicas do not hold it yet.
    store.config.signing.kek_files = vec![new, old[0].clone()];
    reef_store::rotate_key(&store.config, &SystemClock, false)
        .await
        .unwrap();

    store.config.signing.kek_files = old;
    let replica = Store::open(
        &store.config,
        store.s3.clone(),
        Arc::new(SystemClock),
        Arc::new(ScopeAuthorizer),
    )
    .await;
    replica
        .map(drop)
        .expect("the old KEK still opens the current key");
}

/// Removing the old KEK is what follows a `rewrap`, so a rotation beside it
/// must not leave a key under it.
#[tokio::test(flavor = "multi_thread")]
async fn a_rewrap_waits_for_the_rotation_ahead_of_it() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    let dir = tempfile::tempdir().unwrap();
    let old = store.config.signing.kek_files.clone();
    let new = another_kek(dir.path(), "new", 9);
    store.config.signing.kek_files = vec![new.clone(), old[0].clone()];
    let held = store.hold("SELECT 1 FROM signing_keys FOR UPDATE").await;
    let rotate = tokio::spawn({
        let config = store.config.clone();
        async move { reef_store::rotate_key(&config, &SystemClock, false).await }
    });
    store.until_blocked(1).await;
    let rewrap = tokio::spawn({
        let config = store.config.clone();
        async move { reef_store::rewrap_keys(&config).await }
    });
    store.until_blocked(2).await;

    held.commit().await;

    rotate.await.unwrap().unwrap();
    rewrap.await.unwrap().unwrap();
    store.config.signing.kek_files = vec![new];
    let replica = Store::open(
        &store.config,
        store.s3.clone(),
        Arc::new(SystemClock),
        Arc::new(ScopeAuthorizer),
    )
    .await;
    replica
        .map(drop)
        .expect("the new KEK opens the current key");
}

/// Why `serve` would not start on `config`, over `bucket`.
async fn not_started(config: &Config, bucket: Arc<dyn Bucket>) -> StartError {
    let mut seams = Seams::default();
    seams.bucket = Some(bucket);
    match Server::start(config, seams).await {
        Ok(_) => panic!("the server started"),
        Err(error) => error,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_refuses_a_prefix_of_another_store() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let first = TestStore::start(&services).await;
    let mut second = TestStore::start(&services).await;
    second
        .config
        .bucket
        .prefix
        .clone_from(&first.config.bucket.prefix);

    let refused = not_started(&second.config, second.s3.clone()).await;

    assert!(matches!(refused, StartError::OtherStore(_)), "{refused:?}");
    assert_eq!(refused.exit_code(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_refuses_a_bucket_without_conditional_writes() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let faults = store.faults();
    faults.fail(KeyMatch::Any, FailPoint::NoConditional);

    let refused = not_started(&store.config, faults).await;

    assert!(
        matches!(refused, StartError::Probe(ProbeError::NoConditionalWrites)),
        "{refused:?}"
    );
    assert_eq!(refused.exit_code(), 2);
}

/// Only `init` makes a store's first key, so a database that holds none is
/// looked at before anything is made in it.
#[tokio::test(flavor = "multi_thread")]
async fn serve_refuses_a_store_with_no_signing_key() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let empty = TestStore::new(&services).await;
    std::fs::write(&empty.config.signing.kek_files[0], [7_u8; 32]).unwrap();
    let emptied = TestStore::start(&services).await;
    emptied
        .sql()
        .await
        .batch_execute("DELETE FROM signing_keys")
        .await
        .unwrap();

    for store in [&empty, &emptied] {
        let refused = reef_store(store, &["serve"]);

        assert_eq!(refused.status.code(), Some(2), "{}", stderr(&refused));
        let said = stderr(&refused);
        let check = said.find("Check first that database.url").expect(&said);
        let init = said.find("reef-store init").expect(&said);
        assert!(check < init, "{said}");
    }
    let untouched = empty
        .sql()
        .await
        .query_one("SELECT to_regclass('schema_migrations') IS NULL", &[])
        .await
        .unwrap();
    assert!(untouched.get::<_, bool>(0), "a wrong database was migrated");
    assert_eq!(signing_keys(&emptied).await, []);
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_refuses_plaintext_ops_off_loopback_and_a_listener_off_it() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    store.config.ops.address = "0.0.0.0:9464".parse().unwrap();
    let refused = reef_store(&store, &["serve"]);
    assert_eq!(refused.status.code(), Some(2), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("ops.address"),
        "{}",
        stderr(&refused)
    );

    store.config.ops = OpsConfig::default();
    store.config.listen = ListenConfig::default();
    let refused = reef_store(&store, &["serve"]);
    assert_eq!(refused.status.code(), Some(2), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("not a loopback address"),
        "{}",
        stderr(&refused)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_refuses_without_a_kek_file() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    let dir = tempfile::tempdir().unwrap();
    store.config.signing.kek_files = vec![dir.path().join("kek")];

    let refused = reef_store(&store, &["serve"]);

    assert_eq!(refused.status.code(), Some(2), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("KEK file"),
        "{}",
        stderr(&refused)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_never_creates_a_kek() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    // Before `init`, which is when one could be made, and after it.
    for store in [
        TestStore::new(&services).await,
        TestStore::start(&services).await,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("kek");
        let mut config = store.config.clone();
        config.signing.kek_files = vec![absent.clone()];

        let refused = not_started(&config, store.s3.clone()).await;

        assert_eq!(refused.exit_code(), 2, "{refused}");
        assert!(!absent.exists(), "serve made a KEK");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_that_does_not_migrate_refuses_a_database_that_lacks_a_migration() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    store.config.database.migrate_on_start = false;
    Server::start(&store.config, Seams::default())
        .await
        .unwrap()
        .shutdown()
        .await;
    store
        .sql()
        .await
        .batch_execute("DELETE FROM schema_migrations")
        .await
        .unwrap();

    let refused = not_started(&store.config, store.s3.clone()).await;

    assert!(
        refused.to_string().contains("lacks migration 0001_store"),
        "{refused}"
    );
    assert_eq!(refused.exit_code(), 2);
}

/// Two replicas that start on one store together serve its one key and make
/// one TLS identity between them.
#[tokio::test(flavor = "multi_thread")]
async fn first_start_generates_one_key_across_two_replicas() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;

    let (one, other) = tokio::join!(
        Server::start(&store.config, Seams::default()),
        Server::start(&store.config, Seams::default())
    );
    let (one, other) = (one.unwrap(), other.unwrap());

    let keys = signing_keys(&store).await;
    assert_eq!(keys.len(), 1, "{keys:?}");
    let writer = caller();
    for server in [&one, &other] {
        let info = server.store().store_info(&writer).await.unwrap();
        assert_eq!(info.signing_key_id, keys[0].0);
    }
    assert_eq!(one.pin(), other.pin());
}

/// The KEK is replaced one replica at a time: each takes both into its list,
/// `key rewrap` moves what is sealed, and then the old one goes.
#[tokio::test(flavor = "multi_thread")]
async fn rewrap_is_not_a_flag_day() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    let dir = tempfile::tempdir().unwrap();
    let old = store.config.signing.kek_files[0].clone();
    let new = another_kek(dir.path(), "new", 9);
    let lists = |files: &[&PathBuf]| {
        let mut config = store.config.clone();
        config.signing.kek_files = files.iter().map(|&file| file.clone()).collect();
        config
    };
    let serve = async |config: &Config| {
        Server::start(config, Seams::default())
            .await
            .map(|server| server.pin())
    };

    // The first to start holds both, and seals the identity under the KEK the
    // signing key is under, which the other holds.
    let pin = serve(&lists(&[&new, &old])).await.unwrap();
    assert_eq!(serve(&lists(&[&old])).await.unwrap(), pin);

    let both = lists(&[&new, &old]);
    store.config = both.clone();
    let rewrapped = reef_store(&store, &["key", "rewrap"]);
    assert!(rewrapped.status.success(), "{}", stderr(&rewrapped));

    let mut only_new = store.config.clone();
    only_new.signing.kek_files = vec![new];
    assert_eq!(serve(&only_new).await.unwrap(), pin);
    assert_eq!(serve(&both).await.unwrap(), pin);
    let mut only_old = store.config.clone();
    only_old.signing.kek_files = vec![old];
    let refused = serve(&only_old).await.expect_err("the old KEK alone");
    assert!(matches!(refused, StartError::KekMissing(_)), "{refused:?}");
    assert_eq!(refused.exit_code(), 2);
}

/// Losing every KEK loses both private keys. `key rotate --lost-kek` makes a
/// new signing key and deletes the TLS identity, so the next start makes one.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_kek_takes_the_tls_identity_with_it() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::start(&services).await;
    let dir = tempfile::tempdir().unwrap();
    let old = store.config.signing.kek_files.clone();
    let pin = Server::start(&store.config, Seams::default())
        .await
        .unwrap()
        .pin();

    // The KEK is still listed: its identity stays.
    let new = another_kek(dir.path(), "new", 9);
    store.config.signing.kek_files = vec![new.clone(), old[0].clone()];
    let rotated = reef_store(&store, &["key", "rotate", "--lost-kek"]);
    assert!(rotated.status.success(), "{}", stderr(&rotated));
    assert!(!stderr(&rotated).contains(&pin), "{}", stderr(&rotated));

    store.config.signing.kek_files = vec![another_kek(dir.path(), "newest", 11)];
    let refused = reef_store(&store, &["serve"]);
    assert_eq!(refused.status.code(), Some(2), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("key rotate --lost-kek"),
        "{}",
        stderr(&refused)
    );

    let rotated = reef_store(&store, &["key", "rotate", "--lost-kek"]);

    assert!(rotated.status.success(), "{}", stderr(&rotated));
    // Said before it goes, and in the answer.
    let (log, answer) = (
        stderr(&rotated),
        String::from_utf8_lossy(&rotated.stdout).into_owned(),
    );
    assert!(log.contains("deleting the TLS identity"), "{log}");
    assert!(log.contains(&pin), "{log}");
    assert!(answer.contains(&pin), "{answer}");
    let next = Server::start(&store.config, Seams::default())
        .await
        .unwrap()
        .pin();
    assert_ne!(next, pin);
    let printed = reef_store(&store, &["pin"]);
    assert_eq!(String::from_utf8_lossy(&printed.stdout).trim(), next);
}

/// A sealed identity that a listed KEK is the one for is not lost, so nothing
/// deletes it, and `serve` says it is damaged.
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_tls_identity_is_not_a_lost_kek() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    Server::start(&store.config, Seams::default())
        .await
        .unwrap()
        .shutdown()
        .await;
    let sql = store.sql().await;
    sql.batch_execute(
        "UPDATE tls_identity SET sealed_pkcs8 = set_byte(sealed_pkcs8, 20,
             get_byte(sealed_pkcs8, 20) # 1)",
    )
    .await
    .unwrap();

    let refused = not_started(&store.config, store.s3.clone()).await;

    assert!(
        matches!(refused, StartError::Tls(TlsError::Damaged(_))),
        "{refused:?}"
    );
    assert_eq!(refused.exit_code(), 1);
    // Both ways out are named.
    let said = refused.to_string();
    assert!(said.contains("DELETE FROM tls_identity"), "{said}");
    assert!(said.contains("tls.cert_file"), "{said}");
    let rotated = reef_store::rotate_key(&store.config, &SystemClock, true)
        .await
        .unwrap();
    assert_eq!(rotated.dropped_pin, None);
    let kept = sql
        .query_one("SELECT count(*) FROM tls_identity", &[])
        .await
        .unwrap();
    assert_eq!(kept.get::<_, i64>(0), 1);
}

/// The binary mints and revokes; a serving replica hears of both by a notice,
/// not by its timer.
#[tokio::test(flavor = "multi_thread")]
async fn token_create_then_revoke() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let mut seams = Seams::default();
    seams = seams.with_timings(Timings {
        token_poll: Duration::from_hours(1),
        token_age_limit: Duration::from_hours(2),
        ..Timings::default()
    });
    let server = Server::start(&store.config, seams).await.unwrap();
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();

    let made = reef_store(
        &store,
        &["token", "create", "--scope", "read", "--label", "a laptop"],
    );

    assert!(made.status.success(), "{}", stderr(&made));
    let token = String::from_utf8_lossy(&made.stdout).trim().to_owned();
    let (id, secret) = token
        .strip_prefix("reef_")
        .and_then(|rest| rest.split_once('_'))
        .expect("reef_<id>_<secret>");
    assert_eq!((id.len(), secret.len()), (16, 43));
    assert!(!stderr(&made).contains(secret), "{}", stderr(&made));
    timeout(Duration::from_secs(5), async {
        while client::store_info(&channel, &token).await.is_err() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the replica hears of the token");

    // A whole token is not an id, and is not repeated.
    let mistaken = reef_store(&store, &["token", "revoke", &token]);
    assert_eq!(mistaken.status.code(), Some(2), "{}", stderr(&mistaken));
    assert!(!stderr(&mistaken).contains(secret), "{}", stderr(&mistaken));

    let revoked = reef_store(&store, &["token", "revoke", id]);
    assert!(revoked.status.success(), "{}", stderr(&revoked));
    let refused = timeout(Duration::from_secs(5), async {
        loop {
            if let Err(status) = client::store_info(&channel, &token).await {
                break status;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the replica hears of the revocation");
    let detail = reef_api::error::detail(&refused).unwrap();
    assert_eq!(detail.reason, reef_api::error::STORE_TOKEN_INVALID);
    assert_eq!(detail.metadata["state"], "revoked");

    let again = reef_store(&store, &["token", "revoke", id]);
    assert!(again.status.success(), "{}", stderr(&again));
    let none = reef_store(&store, &["token", "revoke", "0000000000000000"]);
    assert_eq!(none.status.code(), Some(1), "{}", stderr(&none));
    let listed = reef_store(&store, &["token", "list"]);
    let lines = String::from_utf8_lossy(&listed.stdout).into_owned();
    assert!(lines.starts_with(id), "{lines}");
    assert!(
        lines.contains("revoked") && lines.contains("a laptop"),
        "{lines}"
    );
    assert!(!lines.contains(secret), "{lines}");
}

/// A row that names a KEK nobody lists is as good as lost, whatever opens it:
/// `serve` reads it by that name. So `--lost-kek` deletes it, and the advice
/// `serve` gives leads somewhere.
#[tokio::test(flavor = "multi_thread")]
async fn an_identity_under_an_unlisted_kek_id_is_replaced() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let serve = async || Server::start(&store.config, Seams::default()).await;
    let pin = serve().await.unwrap().pin();
    store
        .sql()
        .await
        .batch_execute("UPDATE tls_identity SET kek_id = '0000000000000000'")
        .await
        .unwrap();
    let refused = serve().await.err().expect("no listed KEK is that one");
    assert!(
        refused.to_string().contains("key rotate --lost-kek"),
        "{refused}"
    );

    let rotated = reef_store::rotate_key(&store.config, &SystemClock, true)
        .await
        .unwrap();

    assert_eq!(rotated.dropped_pin, Some(pin.clone()));
    assert_ne!(serve().await.unwrap().pin(), pin);
}

/// A read that fails is not a key that does not open, and either is taken back
/// when it is over.
#[tokio::test(flavor = "multi_thread")]
async fn serve_says_what_is_wrong_with_the_signing_key_and_when_it_is_over() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let server = Served::start(&store).await;
    let about_the_key = |level: &'static str| {
        move |event: &serde_json::Value| {
            event["level"] == level
                && event["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("signing key"))
        }
    };
    let sql = store.sql().await;
    sql.batch_execute("ALTER TABLE signing_keys RENAME TO signing_keys_gone")
        .await
        .unwrap();

    server.logs("the read fails", about_the_key("WARN")).await;
    assert_eq!(
        server.logged(about_the_key("ERROR")),
        [] as [serde_json::Value; 0]
    );
    sql.batch_execute("ALTER TABLE signing_keys_gone RENAME TO signing_keys")
        .await
        .unwrap();
    server.logs("the key is back", about_the_key("INFO")).await;

    // A key under a KEK this replica does not hold.
    let dir = tempfile::tempdir().unwrap();
    let mut elsewhere = store.config.clone();
    elsewhere.signing.kek_files = vec![another_kek(dir.path(), "new", 9)];
    reef_store::rotate_key(&elsewhere, &SystemClock, true)
        .await
        .unwrap();
    server
        .logs("the key does not open", about_the_key("ERROR"))
        .await;
}

/// Postgres answers a commit only once a synchronous standby has it, and the
/// command says so while it waits.
#[tokio::test(flavor = "multi_thread")]
async fn token_revoke_says_that_it_waits_for_the_standby() {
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
    let token = client::token(&store.config, Scope::Read).await;
    let id = token.split('_').nth(1).unwrap().to_owned();
    let admin = session(&server.superuser(OLD, store.name())).await;
    let standby = async |names: &str| {
        admin
            .batch_execute(&format!(
                "ALTER SYSTEM SET synchronous_standby_names = '{names}'"
            ))
            .await
            .unwrap();
        admin
            .batch_execute("SELECT pg_reload_conf()")
            .await
            .unwrap();
        until("the setting is read", async || {
            let set = admin
                .query_one("SHOW synchronous_standby_names", &[])
                .await
                .unwrap();
            set.get::<_, &str>(0) == names
        })
        .await;
    };
    standby("absent").await;
    let mut revoking = Command::new(env!("CARGO_BIN_EXE_reef-store"))
        .arg("--config")
        .arg(store.config_file())
        .args(["token", "revoke", &id])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = BufReader::new(revoking.stderr.take().unwrap()).lines();
    let (said, mut heard) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            let _ = said.send(line);
        }
    });

    let waiting = timeout(Duration::from_secs(20), heard.recv()).await;

    // Whatever it says, the server is left able to answer again.
    let still_running = revoking.try_wait().unwrap().is_none();
    standby("").await;
    let done = revoking.wait().unwrap();
    let waiting = waiting
        .expect("the command says nothing while it waits")
        .unwrap();
    assert!(waiting.contains("standby"), "{waiting}");
    assert!(waiting.contains("keeps working"), "{waiting}");
    assert!(still_running, "it gave up waiting");
    assert!(done.success(), "{done}");
}

/// "A request failed on the database" says which call it was, and whose.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_call_is_logged_with_its_method_and_token() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let token = client::token(&store.config, Scope::Read).await;
    let server = Served::start(&store).await;
    let channel = server.connect().await.unwrap();
    store
        .sql()
        .await
        .batch_execute("ALTER TABLE repositories RENAME TO repositories_gone")
        .await
        .unwrap();

    client::get(&channel, &token, "absent").await.unwrap_err();

    let failed = server
        .logs("the failure is logged", |event| {
            event["message"] == "a request failed on the database"
        })
        .await;
    assert_eq!(failed["span"]["method"], "GetRepository", "{failed}");
    assert_eq!(
        failed["span"]["token_id"],
        token.split('_').nth(1).unwrap(),
        "{failed}"
    );
}
