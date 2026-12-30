//! `reef-store migrate`, `init` and `key` (ADR 0129 decisions 3, 8 and 11).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use reef_store::bucket::fault::{FailPoint, KeyMatch};
use reef_store::clock::SystemClock;
use reef_store::{StartError, Store};

use crate::support::TestServices;
use crate::support::store::TestStore;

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
    let sql = store.sql().await;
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
    let open = || Store::open(&renamed, store.s3.clone(), Arc::new(SystemClock));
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
    let replica = Store::open(&store.config, store.s3.clone(), Arc::new(SystemClock)).await;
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
    let replica = Store::open(&store.config, store.s3.clone(), Arc::new(SystemClock)).await;
    replica
        .map(drop)
        .expect("the new KEK opens the current key");
}
