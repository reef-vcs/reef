//! Shared by the integration tests: `TestDaemon` from the library's
//! `testing` feature, and helpers that run the `reef-daemon` binary.

#![allow(
    dead_code,
    unused_imports,
    unreachable_pub,
    reason = "each test file uses a different subset"
)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::ops::{Deref, DerefMut};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
pub use reef_daemon::testing::{
    GIT_ONLY, StoppedDaemon, SyntheticRepo, TestBackend, TestDaemon, init_synthetic_repo,
    init_synthetic_repo_on, short_tmp, test_settings,
};
use tempfile::TempDir;

pub mod load;
pub mod spawned;

/// How long the binary gets to exit after SIGTERM.
pub const BINARY_TIMEOUT: Duration = Duration::from_secs(10);

/// `ms` milliseconds as a request's `google.protobuf.Duration`, for the
/// fields the v0 API took as milliseconds (zero still asks for the
/// default).
pub fn proto_millis(ms: u64) -> prost_types::Duration {
    prost_types::Duration::try_from(Duration::from_millis(ms)).unwrap()
}

/// The id of the operation a response names, empty for none: the v0 API's
/// `op_id` fields.
pub fn op_id(operation: Option<&reef_api::v1::Operation>) -> &str {
    operation.map_or("", |operation| operation.id.as_str())
}

/// A watcher's name, as the v0 API reported it: `notify` or `watchman`.
pub fn watcher_name(watcher: reef_api::v1::WatcherKind) -> &'static str {
    match watcher {
        reef_api::v1::WatcherKind::Notify => "notify",
        reef_api::v1::WatcherKind::Watchman => "watchman",
        reef_api::v1::WatcherKind::Unspecified => "unknown",
    }
}

/// Whether `ws`'s watch is up or not reported: the v0 API's empty
/// `watch_state`, neither `waiting` nor `attaching`.
pub fn is_watched(ws: &reef_api::v1::Workspace) -> bool {
    matches!(
        ws.watch_state(),
        reef_api::v1::WatchState::Attached | reef_api::v1::WatchState::Unspecified
    )
}

/// A short temporary directory for a state directory.
pub fn short_tempdir() -> TempDir {
    tempfile::Builder::new()
        .prefix("reef-")
        .tempdir_in(short_tmp())
        .unwrap()
}

/// The `reef-daemon` binary with a clean environment: `REEF_STATE_DIR` set
/// to `state_dir`, the other Reef and logging variables removed, then
/// `vars` applied. Stdout and stderr are piped.
pub fn daemon_command(state_dir: &Path, vars: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_reef-daemon"));
    for var in [
        "REEF_SOCKET",
        "REEF_CONFIG",
        "REEF_LOG",
        "RUST_LOG",
        "REEF_LOG_FORMAT",
        "NO_COLOR",
    ] {
        command.env_remove(var);
    }
    command
        .env("REEF_STATE_DIR", state_dir)
        .envs(vars.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// A `reef-daemon` child, killed when dropped, so a test that fails leaves
/// no daemon running.
#[derive(Debug)]
pub struct DaemonChild(Option<Child>);

impl Deref for DaemonChild {
    type Target = Child;

    fn deref(&self) -> &Child {
        self.0.as_ref().unwrap()
    }
}

impl DerefMut for DaemonChild {
    fn deref_mut(&mut self) -> &mut Child {
        self.0.as_mut().unwrap()
    }
}

impl Drop for DaemonChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// A header git is configured to send, whose value is a credential.
pub const SECRET_HEADER_VALUE: &str = "reef-test-header-credential";

/// An HTTP git remote on a free loopback port that answers every request
/// with a 500, keeping the request's lines.
#[derive(Debug)]
pub struct RefusingRemote {
    url: String,
    received: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl RefusingRemote {
    pub fn start() -> RefusingRemote {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/repo.git", listener.local_addr().unwrap());
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = std::sync::Arc::clone(&received);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                for line in BufReader::new(&stream).lines() {
                    let line = line.unwrap();
                    if line.is_empty() {
                        break;
                    }
                    kept.lock().unwrap().push(line);
                }
                stream
                    .write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .unwrap();
            }
        });
        RefusingRemote { url, received }
    }

    /// Points `origin` of the git directory `store` here, with
    /// [`SECRET_HEADER_VALUE`] in a header git sends with every request.
    pub fn replace_origin(&self, store: &Path) {
        let header = format!("PRIVATE-TOKEN: {SECRET_HEADER_VALUE}");
        for (key, value) in [
            ("remote.origin.url", self.url.as_str()),
            ("http.extraHeader", header.as_str()),
            ("http.proxy", ""),
        ] {
            let status = Command::new("git")
                .arg("--git-dir")
                .arg(store)
                .args(["config", key, value])
                .status()
                .unwrap();
            assert!(status.success(), "git config {key}");
        }
    }

    /// Whether git sent the header here.
    pub fn received_secret(&self) -> bool {
        let received = self.received.lock().unwrap();
        received
            .iter()
            .any(|line| line.contains(SECRET_HEADER_VALUE))
    }
}

/// Whether `state_dir`'s database, write-ahead log included, holds `text`.
pub fn database_holds(state_dir: &Path, text: &str) -> bool {
    ["reef.sqlite3", "reef.sqlite3-wal"]
        .iter()
        .filter_map(|name| std::fs::read(state_dir.join(name)).ok())
        .any(|bytes| {
            bytes
                .windows(text.len())
                .any(|window| window == text.as_bytes())
        })
}

/// Starts [`daemon_command`].
pub fn spawn_daemon(state_dir: &Path, vars: &[(&str, &str)]) -> DaemonChild {
    DaemonChild(Some(daemon_command(state_dir, vars).spawn().unwrap()))
}

/// Waits until a connection to `socket` is accepted. False if the child
/// exited first.
pub fn wait_until_listening(child: &mut Child, socket: &Path) -> bool {
    let deadline = Instant::now() + spawned::START_TIMEOUT;
    while Instant::now() < deadline {
        // Not `socket.exists()`: the file appears at `bind`, and a connect is
        // refused until `listen`.
        if UnixStream::connect(socket).is_ok() {
            return true;
        }
        if child.try_wait().unwrap().is_some() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "nothing listening at {} after {:?}",
        socket.display(),
        spawned::START_TIMEOUT
    );
}

/// Sends SIGTERM and collects the output, failing if the child takes longer
/// than [`BINARY_TIMEOUT`] to exit.
pub fn terminate(child: DaemonChild) -> Output {
    kill(
        Pid::from_raw(i32::try_from(child.id()).unwrap()),
        Signal::SIGTERM,
    )
    .unwrap();
    wait_with_timeout(child)
}

/// Collects the output of a child that is exiting by itself.
pub fn wait_with_timeout(mut child: DaemonChild) -> Output {
    let deadline = Instant::now() + BINARY_TIMEOUT;
    while child.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "reef-daemon did not exit within {BINARY_TIMEOUT:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    child.0.take().unwrap().wait_with_output().unwrap()
}

/// Runs the binary on a fresh state directory until its socket accepts,
/// then stops it with SIGTERM. Returns the output and the state directory.
/// If the binary exits before listening (bad options), returns that output.
pub fn run_binary(vars: &[(&str, &str)]) -> (Output, TempDir) {
    let tmp = short_tempdir();
    let mut child = spawn_daemon(tmp.path(), vars);
    let output = if wait_until_listening(&mut child, &tmp.path().join("daemon.sock")) {
        terminate(child)
    } else {
        wait_with_timeout(child)
    };
    (output, tmp)
}

/// The daily log files under `<state>/logs`.
pub fn log_files(state_dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = std::fs::read_dir(state_dir.join("logs"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("daemon.log"))
        })
        .collect();
    files.sort();
    files
}

/// Set in the process [`in_own_process`] starts.
const OWN_PROCESS: &str = "REEF_TEST_OWN_PROCESS";

/// Whether the calling test has this process to itself, which a test needs
/// to install its own global subscriber: `cargo test` runs a file's tests in
/// one process, where only the first install takes, and that subscriber
/// collects every test's lines. `false` means the test has now run, and
/// passed, alone in a new process, so return:
///
/// ```ignore
/// if !common::in_own_process() {
///     return;
/// }
/// ```
///
/// nextest already gives each test its own process, and says so in
/// `NEXTEST_EXECUTION_MODE`, so there this is `true` at once: a child's
/// output is held until it exits, and a timeout would lose it.
pub fn in_own_process() -> bool {
    if std::env::var_os(OWN_PROCESS).is_some()
        || std::env::var_os("NEXTEST_EXECUTION_MODE").is_some_and(|mode| mode == "process-per-test")
    {
        return true;
    }
    // libtest names a test's thread after the test.
    let thread = std::thread::current();
    let test = thread.name().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact"])
        .env(OWN_PROCESS, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    // A name that matches no test succeeds too.
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{test} in its own process: {}\n{stdout}{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

/// The daemon's log lines in this test process, from the one subscriber
/// every test here installs (the first call wins; nextest runs each test in
/// its own process, `cargo test` shares one). `TEST_LOG=reef_daemon=debug`
/// also prints them.
pub fn logs() -> &'static LogCapture {
    static LOGS: std::sync::OnceLock<LogCapture> = std::sync::OnceLock::new();
    LOGS.get_or_init(|| {
        let echo = std::env::var("TEST_LOG").ok();
        let capture = LogCapture(std::sync::Arc::default(), echo.is_some());
        let writer = capture.clone();
        let filter = echo.unwrap_or_else(|| "reef_daemon=info".to_owned());
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .try_init();
        capture
    })
}

/// Captured log text, and whether to echo it; see [`logs`].
#[derive(Clone)]
pub struct LogCapture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>, bool);

impl LogCapture {
    /// Whether one line holds every one of `parts`.
    pub fn has_line(&self, parts: &[&str]) -> bool {
        self.count(parts) > 0
    }

    /// How many lines hold every one of `parts`.
    pub fn count(&self, parts: &[&str]) -> usize {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .lines()
            .filter(|line| parts.iter().all(|part| line.contains(part)))
            .count()
    }
}

impl std::io::Write for LogCapture {
    #[allow(clippy::print_stderr, reason = "TEST_LOG echoes the daemon's logs")]
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        if self.1 {
            eprint!("{}", String::from_utf8_lossy(bytes));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
