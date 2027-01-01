//! The CLI against a 0.1 daemon (R2.01, tests 15 to 17): `daemon status`
//! and `stop` still work, a busy one is named with exit 9, and an idle one
//! is restarted; `reef mcp` does the same per call (R2.13, test 19).
//!
//! The 0.1 daemon is a fake: this test binary run again as its ignored
//! `fake_v0_daemon` test, serving only `reef.daemon.v0.Daemon/Status` from
//! `reef_api::v0` the way 0.1.0 answered it, writing the pid file, and
//! exiting on SIGTERM. Every other v0 or v1 call gets tonic's bare
//! `UNIMPLEMENTED`, as a real 0.1.0 daemon answers a v1 client.
//!
//! With `FAKE_V1_VERSION` set it serves `reef.api.v1.DaemonService` instead,
//! as a daemon of that release would, for what `reef backup` refuses (#761).
//!
//! With `FAKE_LINGER_SECS` set it serves v1 as this release, holds the state
//! directory's lock, and after SIGTERM removes its pid file and socket but
//! keeps the lock that long, as a daemon with file work left does (#786).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use assert_cmd::Command;
use common::mcp::Mcp;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use reef_api::v0::daemon_server::{Daemon, DaemonServer};
use reef_api::v0::{StatusRequest, StatusResponse};
use reef_api::v1::daemon_service_server::{DaemonService, DaemonServiceServer};
use reef_api::v1::{
    CreateWebSessionRequest, CreateWebSessionResponse, GetDaemonStatusRequest,
    GetDaemonStatusResponse,
};
use reef_daemon::testing::short_tmp;
use serde_json::{Value, json};
use tempfile::TempDir;
use tonic::{Request, Response, Status};

mod common;

const SOCKET_ENV: &str = "FAKE_V0_SOCKET";
const STATE_ENV: &str = "FAKE_V0_STATE";
const ACTIVE_ENV: &str = "FAKE_V0_ACTIVE";
const V1_ENV: &str = "FAKE_V1_VERSION";
const LINGER_ENV: &str = "FAKE_LINGER_SECS";
/// Longer than the 15 s `reef daemon stop` and autostart give a daemon that
/// is still serving.
const LINGER: Duration = Duration::from_secs(17);
/// What the fake reports, as 0.1.0 did.
const FAKE_VERSION: &str = "0.1.0";

/// The fake's `Daemon` service.
struct Fake {
    socket: String,
    state: String,
    active: u32,
}

#[tonic::async_trait]
impl Daemon for Fake {
    async fn status(
        &self,
        _request: Request<StatusRequest>,
    ) -> Result<Response<StatusResponse>, Status> {
        Ok(Response::new(StatusResponse {
            version: FAKE_VERSION.to_owned(),
            pid: std::process::id(),
            uptime_ms: 1,
            state_dir: self.state.clone(),
            socket: self.socket.clone(),
            schema_version: 5,
            repositories: 1,
            backends: Vec::new(),
            active_workspaces: self.active,
        }))
    }
}

/// The fake v1 `DaemonService`, of the release it names.
struct FakeV1(String);

#[tonic::async_trait]
impl DaemonService for FakeV1 {
    async fn get_daemon_status(
        &self,
        _request: Request<GetDaemonStatusRequest>,
    ) -> Result<Response<GetDaemonStatusResponse>, Status> {
        Ok(Response::new(GetDaemonStatusResponse {
            version: self.0.clone(),
            pid: std::process::id(),
            ..Default::default()
        }))
    }

    async fn create_web_session(
        &self,
        _request: Request<CreateWebSessionRequest>,
    ) -> Result<Response<CreateWebSessionResponse>, Status> {
        Err(Status::unimplemented(""))
    }
}

/// The fake daemon; does nothing unless a test started it.
#[test]
#[ignore = "the fake 0.1 daemon of the old_* tests, which start it"]
fn fake_v0_daemon() {
    let (Ok(socket), Ok(state)) = (std::env::var(SOCKET_ENV), std::env::var(STATE_ENV)) else {
        return;
    };
    let active = std::env::var(ACTIVE_ENV)
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(0);
    let pid_file = Path::new(&state).join("daemon.pid");
    let linger = std::env::var(LINGER_ENV)
        .ok()
        .and_then(|text| text.parse().ok())
        .map(Duration::from_secs);
    let lock = linger.map(|_| {
        let path = Path::new(&state).join("daemon.lock");
        std::fs::write(&path, format!("{}\n", std::process::id())).unwrap();
        let file = std::fs::File::open(path).unwrap();
        file.lock().unwrap();
        file
    });
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        std::fs::write(&pid_file, format!("{}\n", std::process::id())).unwrap();
        let mut term =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
        let v1 = std::env::var(V1_ENV)
            .ok()
            .or_else(|| linger.map(|_| env!("CARGO_PKG_VERSION").to_owned()))
            .map(FakeV1);
        let v0 = v1.is_none().then(|| Fake {
            socket: socket.clone(),
            state: state.clone(),
            active,
        });
        tonic::transport::Server::builder()
            .add_optional_service(v0.map(DaemonServer::new))
            .add_optional_service(v1.map(DaemonServiceServer::new))
            .serve_with_incoming_shutdown(
                tokio_stream::wrappers::UnixListenerStream::new(listener),
                async move {
                    term.recv().await;
                },
            )
            .await
            .unwrap();
    });
    // As a daemon's last step of shutdown, which `reef daemon stop` waits
    // for.
    let _ = std::fs::remove_file(&pid_file);
    let _ = std::fs::remove_file(&socket);
    if let Some(linger) = linger {
        std::thread::sleep(linger);
        drop(lock);
    }
}

/// A running fake, reaped by a thread so `stop` sees its pid gone; killed
/// on drop.
struct FakeDaemon {
    pid: u32,
    exited: Arc<AtomicBool>,
}

impl FakeDaemon {
    fn spawn(state: &Path, socket: &Path, active: u32) -> FakeDaemon {
        Self::start(state, socket, (ACTIVE_ENV, &active.to_string()))
    }

    fn lingering(state: &Path, socket: &Path) -> FakeDaemon {
        Self::start(state, socket, (LINGER_ENV, &LINGER.as_secs().to_string()))
    }

    fn start(state: &Path, socket: &Path, (name, value): (&str, &str)) -> FakeDaemon {
        let child: Child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "fake_v0_daemon", "--ignored", "--nocapture"])
            .env(SOCKET_ENV, socket)
            .env(STATE_ENV, state)
            .env(name, value)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let exited = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&exited);
        std::thread::spawn(move || {
            let mut child = child;
            let _ = child.wait();
            flag.store(true, Ordering::SeqCst);
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        while !(socket.exists() && state.join("daemon.pid").exists()) {
            assert!(Instant::now() < deadline, "the fake daemon did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        FakeDaemon { pid, exited }
    }

    fn exited(&self) -> bool {
        self.exited.load(Ordering::SeqCst)
    }

    /// Whether it exits within 15 s.
    fn exits(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !self.exited() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        if !self.exited() {
            let _ = kill(
                Pid::from_raw(i32::try_from(self.pid).unwrap()),
                Signal::SIGTERM,
            );
        }
    }
}

/// A short state directory (for the socket path), and a copy of `reef`
/// with this build's `reef-daemon` beside it and nothing on `PATH`, so a
/// restarted daemon is this build's.
struct Setup {
    tmp: TempDir,
}

impl Setup {
    fn new() -> Setup {
        let tmp = tempfile::Builder::new()
            .prefix("reef-")
            .tempdir_in(short_tmp())
            .unwrap();
        std::fs::create_dir(tmp.path().join("state")).unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let exe = bin.join("reef");
        std::fs::copy(env!("CARGO_BIN_EXE_reef"), &exe).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        common::daemon_beside(&bin);
        Setup { tmp }
    }

    fn state(&self) -> PathBuf {
        self.tmp.path().join("state")
    }

    fn socket(&self) -> PathBuf {
        self.state().join("daemon.sock")
    }

    fn reef(&self, args: &[&str]) -> Output {
        let bin = self.tmp.path().join("bin");
        let mut command = Command::new(bin.join("reef"));
        for var in [
            "REEF_CONFIG",
            "REEF_LOG",
            "RUST_LOG",
            "REEF_OUTPUT",
            "REEF_WORKSPACE",
        ] {
            command.env_remove(var);
        }
        command
            .env("REEF_STATE_DIR", self.state())
            .env("REEF_SOCKET", self.socket())
            .env("PATH", &bin)
            .args(["-o", "json"])
            .args(args);
        command.output().unwrap()
    }

    /// Whether some process holds the state directory's lock.
    fn locked(&self) -> bool {
        let file = std::fs::File::open(self.state().join("daemon.lock")).unwrap();
        file.try_lock().is_err()
    }

    /// `reef mcp` as [`Setup::reef`] runs a command, from the temporary
    /// directory.
    fn mcp(&self) -> tokio::process::Command {
        let bin = self.tmp.path().join("bin");
        let mut command = tokio::process::Command::new(bin.join("reef"));
        for var in [
            "REEF_CONFIG",
            "REEF_LOG",
            "RUST_LOG",
            "REEF_OUTPUT",
            "REEF_WORKSPACE",
        ] {
            command.env_remove(var);
        }
        command
            .env("REEF_STATE_DIR", self.state())
            .env("REEF_SOCKET", self.socket())
            .env("PATH", &bin)
            .current_dir(self.tmp.path())
            .arg("mcp");
        command
    }
}

impl Drop for Setup {
    /// Stops a daemon a test restarted.
    fn drop(&mut self) {
        if let Some(pid) = std::fs::read_to_string(self.state().join("daemon.pid"))
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
        {
            let _ = kill(Pid::from_raw(pid), Signal::SIGTERM);
        }
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn json(output: &Output) -> Value {
    assert!(output.status.success(), "{}", stderr(output));
    serde_json::from_slice(&output.stdout).unwrap()
}

/// The JSON error object, after asserting exit 9 and kind `unsupported`.
fn unsupported(output: &Output) -> Value {
    assert_eq!(output.status.code(), Some(9), "{}", stderr(output));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    let error = value["error"].clone();
    assert_eq!(error["kind"], "unsupported", "{value}");
    assert_eq!(error["reason"], "API_VERSION_MISMATCH", "{value}");
    error
}

// 15
#[test]
fn old_daemon_status_and_stop() {
    let setup = Setup::new();
    let fake = FakeDaemon::spawn(&setup.state(), &setup.socket(), 3);
    let status = json(&setup.reef(&["daemon", "status"]));
    assert_eq!(status["api"], "v0", "{status}");
    assert_eq!(status["api_revision"], Value::Null);
    assert_eq!(status["version"], FAKE_VERSION);
    assert_eq!(status["pid"], fake.pid);
    assert_eq!(status["active_workspaces"], 3);
    let stopped = json(&setup.reef(&["daemon", "stop"]));
    assert_eq!(stopped["pid"], fake.pid);
    assert!(fake.exits(), "the fake is still running after stop");
}

// 16
#[test]
fn old_busy_daemon_is_named() {
    let setup = Setup::new();
    let fake = FakeDaemon::spawn(&setup.state(), &setup.socket(), 2);
    let socket = setup.socket().display().to_string();
    let error = unsupported(&setup.reef(&["--socket", &socket, "ws", "list"]));
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("API v0"), "{message}");
    assert!(
        error["hint"]
            .as_str()
            .unwrap()
            .contains("2 active workspaces"),
        "{error}"
    );
    assert_eq!(
        error["next"],
        serde_json::json!(["reef", "--socket", socket, "daemon", "stop"])
    );
    std::thread::sleep(Duration::from_millis(200));
    assert!(!fake.exited(), "a busy daemon must not be stopped");
}

// 17
#[test]
fn old_idle_daemon_is_restarted() {
    let setup = Setup::new();
    let fake = FakeDaemon::spawn(&setup.state(), &setup.socket(), 0);
    let output = setup.reef(&["ws", "list"]);
    assert_eq!(json(&output), Value::Array(Vec::new()));
    let text = stderr(&output);
    assert!(
        text.contains("reef: restarted the daemon (reef 0.1.0, API v0, was running)"),
        "{text}"
    );
    assert!(fake.exits(), "the old daemon is still running");
    let status = json(&setup.reef(&["daemon", "status"]));
    assert_eq!(status["api"], "v1", "{status}");
    assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));
    assert_ne!(status["pid"], fake.pid);
    json(&setup.reef(&["daemon", "stop"]));

    // With --no-autostart the same command is refused instead.
    let setup = Setup::new();
    let fake = FakeDaemon::spawn(&setup.state(), &setup.socket(), 0);
    let error = unsupported(&setup.reef(&["--no-autostart", "ws", "list"]));
    assert_eq!(error["next"], serde_json::json!(["reef", "daemon", "stop"]));
    assert!(!fake.exited());
}

/// `reef daemon start` against a 0.1 daemon applies the same rule: an idle
/// one is restarted, a busy one is named.
#[test]
fn old_daemon_start_restarts_an_idle_one_and_names_a_busy_one() {
    let setup = Setup::new();
    let fake = FakeDaemon::spawn(&setup.state(), &setup.socket(), 0);
    let output = setup.reef(&["daemon", "start"]);
    let status = json(&output);
    assert_eq!(status["api"], "v1", "{status}");
    assert!(
        stderr(&output).contains("reef: restarted the daemon (reef 0.1.0, API v0, was running)"),
        "{}",
        stderr(&output)
    );
    assert!(fake.exits(), "the old daemon is still running");
    json(&setup.reef(&["daemon", "stop"]));

    let setup = Setup::new();
    let fake = FakeDaemon::spawn(&setup.state(), &setup.socket(), 1);
    let error = unsupported(&setup.reef(&["daemon", "start"]));
    assert!(
        error["hint"]
            .as_str()
            .unwrap()
            .contains("1 active workspace;"),
        "{error}"
    );
    std::thread::sleep(Duration::from_millis(200));
    assert!(!fake.exited(), "a busy daemon must not be stopped");
}

/// R2.13 test 19: a tool call against a busy 0.1 daemon is a tool error
/// naming it, and against an idle one restarts it and answers.
#[test]
fn mcp_against_an_old_daemon() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let all = json!({"all_repositories": true});
    let setup = Setup::new();
    let fake = FakeDaemon::spawn(&setup.state(), &setup.socket(), 2);
    runtime.block_on(async {
        let mut mcp = Mcp::start(setup.mcp()).await;
        let error = mcp.err("list_workspaces", all.clone()).await;
        assert_eq!(error["kind"], "unsupported", "{error}");
        assert_eq!(error["reason"], "API_VERSION_MISMATCH");
        assert_eq!(error["next"], json!(["reef", "daemon", "stop"]));
        assert!(mcp.close().await.0.success());
    });
    assert!(!fake.exited(), "a busy daemon must not be stopped");

    let setup = Setup::new();
    let fake = FakeDaemon::spawn(&setup.state(), &setup.socket(), 0);
    runtime.block_on(async {
        let mut mcp = Mcp::start(setup.mcp()).await;
        let listed = mcp.ok("list_workspaces", all.clone()).await;
        assert_eq!(listed["workspaces"], json!([]), "{listed}");
        let stderr = mcp.stderr();
        assert!(stderr.contains("reef: restarted the daemon"), "{stderr}");
        assert!(mcp.close().await.0.success());
    });
    assert!(fake.exits(), "the old daemon is still running");
}

/// #761: the daemon does a backup's copy, so `reef backup` refuses one older
/// than itself, before it asks anything of it.
#[test]
fn backup_refuses_an_older_daemon() {
    let setup = Setup::new();
    let _fake = FakeDaemon::start(&setup.state(), &setup.socket(), (V1_ENV, "0.5.0"));
    let dest = setup.tmp.path().join("backup");
    let error = unsupported(&setup.reef(&["backup", dest.to_str().unwrap()]));
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("reef 0.5.0, older than"), "{error}");
    let hint = error["hint"].as_str().unwrap();
    assert!(
        hint.contains("\"Upgrading from 0.5\" in the changelog"),
        "{error}"
    );
    // Nothing to run: stopping the daemon comes after the way back.
    assert_eq!(error["next"], json!(null), "{error}");
    assert!(!dest.exists());
}

/// #786: `stop` returns once the lock is free, not once the socket is gone,
/// so a restore or a start right after it finds the state directory free.
#[test]
fn stop_waits_for_a_daemon_finishing_its_file_work() {
    let setup = Setup::new();
    let fake = FakeDaemon::lingering(&setup.state(), &setup.socket());
    let output = setup.reef(&["daemon", "stop"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!setup.locked(), "stop returned while the lock was held");
    assert!(
        stderr(&output).contains("stopped serving and is finishing file work"),
        "{}",
        stderr(&output)
    );
    assert!(fake.exits());
}

/// #786: a command after a daemon was told to stop waits for its lock, past
/// the 15 s a silent holder gets, says so, and starts the next daemon.
#[test]
fn a_command_waits_for_a_daemon_finishing_its_file_work() {
    let setup = Setup::new();
    let fake = FakeDaemon::lingering(&setup.state(), &setup.socket());
    kill(
        Pid::from_raw(i32::try_from(fake.pid).unwrap()),
        Signal::SIGTERM,
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while setup.state().join("daemon.pid").exists() {
        assert!(Instant::now() < deadline, "the fake did not stop serving");
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = setup.reef(&["repo", "list"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stderr(&output);
    assert!(
        text.contains(&format!(
            "reef: waiting up to 300s for reef-daemon (pid {})",
            fake.pid
        )),
        "{text}"
    );
    assert!(text.contains("reef: started daemon (pid "), "{text}");
}
