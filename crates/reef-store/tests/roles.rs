//! The database roles a store can be run as (ADR 0129 decision 3).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

mod support;

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reef_api::store::v1;
use reef_store::Store;
use reef_store::clock::SystemClock;
use reef_store::testing::Knobs;

use support::TestServices;
use support::store::{BY_HAND, TestStore, caller, create_request};

/// An initialized store's configuration under one `ownership.instance`,
/// whatever address its replicas reach the database by.
async fn new_store(services: &TestServices) -> TestStore {
    let mut store = TestStore::new(services).await;
    store.config.ownership.instance = Some("behind-a-peer".to_owned());
    store
}

/// What a role that cannot end a lost lock session is told while none is lost.
const COULD_NOT: &str = "if this replica loses its ownership session";
/// What it is told once one is.
const DID_NOT: &str = "a lost ownership session";

/// The log lines a test's own thread has warned in.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<u8>>>);

impl Warnings {
    /// Collects from now until the guard is dropped.
    fn collect(&self) -> tracing::subscriber::DefaultGuard {
        let into = self.clone();
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_writer(move || into.clone())
                .finish(),
        )
    }

    fn take(&self) -> String {
        String::from_utf8(std::mem::take(&mut self.0.lock().unwrap())).unwrap()
    }
}

impl Write for Warnings {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A replica of `store` becomes owner-valid and creates a repository. Then it
/// loses its lock session, which it is still to end, and takes the lock again.
/// Returns what it warned of before the loss, and after it.
async fn writes_and_takes_the_lock_again(store: &TestStore) -> (String, String) {
    let warnings = Warnings::default();
    let _collecting = warnings.collect();
    let peer = store.proxy(None).await;
    let knobs = Knobs {
        statement_limit: Duration::from_secs(1),
        ..BY_HAND
    };
    let replica = Store::open_with(
        &store.through(&peer),
        store.s3.clone(),
        Arc::new(SystemClock),
        knobs,
    )
    .await
    .unwrap();
    assert_eq!(replica.hooks().beat().await, "advanced");
    assert!(replica.hooks().is_owner_valid());
    replica
        .create_repository(&caller(), create_request("made"))
        .await
        .unwrap();
    replica
        .get_repository(v1::GetRepositoryRequest {
            repository: "made".to_owned(),
        })
        .await
        .unwrap();

    let before = warnings.take();

    peer.cut();

    assert_eq!(replica.hooks().beat().await, "failed");
    assert_eq!(replica.hooks().beat().await, "advanced");
    (before, warnings.take())
}

/// The first beat of a role that is not shown its own backend says what would
/// happen, and nothing later says a session could not be ended.
fn assert_told_at_the_start(before: &str, after: &str, why: &str) {
    assert!(before.contains(COULD_NOT), "{before}");
    assert!(before.contains(why), "{before}");
    assert!(!before.contains(DID_NOT), "{before}");
    assert!(!after.contains(COULD_NOT), "said twice: {after}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_that_switches_to_the_owning_role_writes() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = new_store(&services).await;
    store.log_in_through_a_member().await;
    store.init().await;

    let (before, after) = writes_and_takes_the_lock_again(&store).await;
    assert_told_at_the_start(&before, &after, "does not show this session");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_role_that_may_not_read_pg_stat_activity_writes() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = new_store(&services).await;
    store.init().await;
    store
        .sql()
        .await
        .batch_execute("REVOKE SELECT ON pg_catalog.pg_stat_activity FROM PUBLIC")
        .await
        .unwrap();

    let (before, after) = writes_and_takes_the_lock_again(&store).await;
    assert_told_at_the_start(&before, &after, "pg_stat_activity");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_role_with_track_activities_off_is_told_at_the_start() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = new_store(&services).await;
    store.init().await;
    store
        .admin()
        .await
        .batch_execute(&format!(
            "ALTER ROLE {} SET track_activities = off",
            store.name()
        ))
        .await
        .unwrap();

    let (before, after) = writes_and_takes_the_lock_again(&store).await;
    assert_told_at_the_start(&before, &after, "track_activities");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_role_that_may_not_end_a_backend_writes() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = new_store(&services).await;
    store.init().await;
    store
        .sql()
        .await
        .batch_execute(
            "REVOKE EXECUTE ON FUNCTION pg_catalog.pg_terminate_backend(integer, bigint)
             FROM PUBLIC",
        )
        .await
        .unwrap();

    let (before, after) = writes_and_takes_the_lock_again(&store).await;
    assert!(!before.contains("ownership session"), "{before}");
    assert!(after.contains(DID_NOT), "{after}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_role_that_may_not_ask_when_the_server_started_does_not_start() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = new_store(&services).await;
    store.init().await;
    store
        .sql()
        .await
        .batch_execute(
            "REVOKE EXECUTE ON FUNCTION pg_catalog.pg_postmaster_start_time() FROM PUBLIC",
        )
        .await
        .unwrap();

    let opened = Store::open(&store.config, store.s3.clone(), Arc::new(SystemClock)).await;
    assert!(opened.is_err(), "a replica opened that cannot date a read");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_role_that_may_not_read_the_system_identifier_is_told_it() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = new_store(&services).await;
    store.init().await;
    let sql = store.sql().await;
    let identifier: i64 = sql
        .query_one("SELECT system_identifier FROM pg_control_system()", &[])
        .await
        .unwrap()
        .get(0);
    sql.batch_execute("REVOKE EXECUTE ON FUNCTION pg_catalog.pg_control_system() FROM PUBLIC")
        .await
        .unwrap();

    let opened = Store::open(&store.config, store.s3.clone(), Arc::new(SystemClock)).await;
    assert!(opened.is_err(), "a replica opened without the identifier");

    store.config.ownership.system_identifier = Some(identifier.cast_unsigned());
    writes_and_takes_the_lock_again(&store).await;
}

/// The grants the README names, and no more: every command and a replica's
/// requests work with them, and `init` fails without any one.
#[tokio::test(flavor = "multi_thread")]
async fn the_grants_the_readme_names_are_enough_and_each_is_needed() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = new_store(&services).await;
    let role = store.name().to_owned();
    store
        .admin()
        .await
        .batch_execute(&format!(
            "ALTER DATABASE {role} OWNER TO CURRENT_USER;
             REVOKE ALL ON DATABASE {role} FROM PUBLIC"
        ))
        .await
        .unwrap();
    let sql = store.sql().await;
    sql.batch_execute("REVOKE ALL ON SCHEMA public FROM PUBLIC")
        .await
        .unwrap();
    let grants = [
        format!("CONNECT ON DATABASE {role}"),
        "USAGE ON SCHEMA public".to_owned(),
        "CREATE ON SCHEMA public".to_owned(),
    ];
    for grant in &grants {
        sql.batch_execute(&format!("GRANT {grant} TO {role}"))
            .await
            .unwrap();
    }
    for grant in &grants {
        sql.batch_execute(&format!("REVOKE {grant} FROM {role}"))
            .await
            .unwrap();
        let refused = reef_store::init(&store.config, store.s3.clone(), &SystemClock, true).await;
        assert!(refused.is_err(), "init ran without {grant}");
        sql.batch_execute(&format!("GRANT {grant} TO {role}"))
            .await
            .unwrap();
    }

    store.init().await;
    reef_store::migrate(&store.config, &SystemClock)
        .await
        .unwrap();
    let (before, after) = writes_and_takes_the_lock_again(&store).await;
    assert!(
        !before.contains("ownership session") && !after.contains("cannot"),
        "a plain owner was warned: {before}{after}"
    );
    reef_store::rotate_key(&store.config, &SystemClock, false)
        .await
        .unwrap();
    reef_store::rewrap_keys(&store.config).await.unwrap();
}
