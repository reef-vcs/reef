//! `reef-store serve` as a process of its own, and what it logs.

use std::io::{BufRead as _, BufReader};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use reef_store::config::Config;
use tonic::transport::Channel;

use super::client;
use super::store::{TestStore, until};

/// A serving process, killed with the test that leaves it.
pub(crate) struct Served {
    child: Child,
    address: SocketAddr,
    /// Where health and metrics are.
    pub(crate) ops: SocketAddr,
    pin: String,
    /// Every event logged so far.
    log: Arc<Mutex<Vec<serde_json::Value>>>,
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Served {
    pub(crate) async fn start(store: &TestStore) -> Self {
        Self::start_logging(store, "info").await
    }

    /// [`Self::start`], logging what `filter` lets through.
    pub(crate) async fn start_logging(store: &TestStore, filter: &str) -> Self {
        Self::from_file(&store.config_file(), filter).await
    }

    /// [`Self::start`], on a configuration of the test's own.
    pub(crate) async fn on(config: &Config) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        std::fs::write(&file, toml::to_string(config).unwrap()).unwrap();
        Self::from_file(&file, "info").await
    }

    async fn from_file(config: &Path, filter: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_reef-store"))
            .arg("--config")
            .arg(config)
            .arg("serve")
            .env_remove("RUST_LOG")
            .env("REEF_LOG", filter)
            .env_remove("REEF_LOG_FORMAT")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let log = Arc::new(Mutex::new(Vec::new()));
        // The pipe is read to its end, so that the server never waits for it.
        let written = Arc::clone(&log);
        std::thread::spawn(move || {
            for line in lines.map_while(Result::ok) {
                if let Ok(event) = serde_json::from_str(&line) {
                    written.lock().unwrap().push(event);
                }
            }
        });
        let mut served = Self {
            child,
            address: SocketAddr::from(([127, 0, 0, 1], 0)),
            ops: SocketAddr::from(([127, 0, 0, 1], 0)),
            pin: String::new(),
            log,
        };
        let said = served
            .logs("serving", |event| event["message"] == "serving")
            .await;
        served.address = said["address"].as_str().unwrap().parse().unwrap();
        said["pin"].as_str().unwrap().clone_into(&mut served.pin);
        let ops = served
            .logs("serving health", |event| {
                event["message"] == "serving health and metrics"
            })
            .await;
        served.ops = ops["address"].as_str().unwrap().parse().unwrap();
        served
    }

    /// The first event `wanted` answers true for, once there is one.
    pub(crate) async fn logs(
        &self,
        what: &str,
        wanted: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let mut found = None;
        until(what, async || {
            found = self.logged(&wanted).into_iter().next();
            found.is_some()
        })
        .await;
        found.unwrap()
    }

    /// Every event so far that `wanted` answers true for.
    pub(crate) fn logged(
        &self,
        wanted: impl Fn(&serde_json::Value) -> bool,
    ) -> Vec<serde_json::Value> {
        let log = self.log.lock().unwrap();
        log.iter().filter(|event| wanted(event)).cloned().collect()
    }

    /// Where the API listens.
    pub(crate) fn address(&self) -> SocketAddr {
        self.address
    }

    pub(crate) async fn connect(&self) -> Result<Channel, tonic::transport::Error> {
        client::connect(self.address, &self.pin).await
    }

    pub(crate) fn terminate(&self) {
        let sent = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
    }

    pub(crate) async fn exit_code(&mut self) -> Option<i32> {
        let mut status = None;
        until("the server exits", async || {
            status = self.child.try_wait().unwrap();
            status.is_some()
        })
        .await;
        status.unwrap().code()
    }
}
