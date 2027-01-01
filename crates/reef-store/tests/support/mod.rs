//! The services the integration tests run against, as
//! `scripts/store-services.sh` writes them to `target/store-services.env`,
//! and in [`store`] a store of its own on them for one test.

#![allow(
    dead_code,
    reason = "each test binary uses its own part of the helpers"
)]

pub(crate) mod balancer;
pub(crate) mod client;
pub(crate) mod control;
pub(crate) mod http2;
pub(crate) mod postgres;
pub(crate) mod proxy;
pub(crate) mod serve;
pub(crate) mod store;

use std::path::Path;

use reef_store::config::BucketConfig;

/// Set where the services are not optional, so a test fails rather than
/// skips without them.
const REQUIRE: &str = "REEF_STORE_TESTS_REQUIRE_SERVICES";

/// Postgres, and an S3 server with one bucket.
pub(crate) struct TestServices {
    database_url: String,
    endpoint: String,
    bucket: String,
    access_key: String,
    secret_key: String,
}

impl TestServices {
    /// The services the environment names; `None`, after saying so, when it
    /// names none.
    pub(crate) fn from_env() -> Option<Self> {
        let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        let Some(endpoint) = var("REEF_STORE_TEST_S3_ENDPOINT") else {
            assert!(
                var(REQUIRE).as_deref() != Some("1"),
                "{REQUIRE}=1, and REEF_STORE_TEST_S3_ENDPOINT is unset"
            );
            println!("skipped: no S3 (REEF_STORE_TEST_S3_ENDPOINT unset)");
            return None;
        };
        let required = |name: &str| var(name).unwrap_or_else(|| panic!("{name} is unset"));
        Some(Self {
            database_url: required("REEF_STORE_TEST_DATABASE_URL"),
            endpoint,
            bucket: required("REEF_STORE_TEST_S3_BUCKET"),
            access_key: required("REEF_STORE_TEST_S3_ACCESS_KEY"),
            secret_key: required("REEF_STORE_TEST_S3_SECRET_KEY"),
        })
    }

    /// The same S3 server, with the Postgres whose socket for `port` is in `dir`.
    pub(crate) fn on_socket(self, dir: &Path, port: u16) -> Self {
        let dir = dir.display().to_string().replace('/', "%2F");
        Self {
            database_url: format!("postgresql://postgres@{dir}:{port}/postgres"),
            ..self
        }
    }

    /// The `[bucket]` section for the test bucket, its credential files
    /// written into `dir`.
    pub(crate) fn bucket_config(&self, dir: &Path) -> BucketConfig {
        let file = |name: &str, contents: &str| {
            let path = dir.join(name);
            std::fs::write(&path, contents).unwrap();
            path
        };
        BucketConfig {
            endpoint: self.endpoint.clone(),
            name: self.bucket.clone(),
            access_key_id_file: file("access_key_id", &self.access_key),
            secret_access_key_file: file("secret_access_key", &self.secret_key),
            ..BucketConfig::default()
        }
    }
}
