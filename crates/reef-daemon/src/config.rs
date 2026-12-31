//! Where the daemon keeps its state, and the configuration it runs with
//! (ADR 0013).
//!
//! [`Config::load`] is the one entry point: the daemon and `reef config show`
//! both resolve their configuration through it. It reads nothing of jj's own
//! user configuration.
//!
//! Precedence, lowest first: the built-in default, `config.toml`, the
//! environment (`REEF_STATE_DIR`, `REEF_SOCKET`, `REEF_CONFIG`; the R0.09
//! `REEF_LOG*` variables are read by the binaries), then a [`PathOverrides`]
//! field (the binaries' flags). There is no generic `REEF_<SECTION>_<KEY>`
//! mapping. [`Config::sources`] records which layer won for each key.
//!
//! Platform defaults:
//!
//! | | Linux | macOS |
//! | --- | --- | --- |
//! | state directory | `$XDG_STATE_HOME/reef` (default `~/.local/state/reef`) | `~/Library/Application Support/reef` |
//! | socket | `$XDG_RUNTIME_DIR/reef/daemon.sock`, else `<state>/daemon.sock` | `<state>/daemon.sock` |
//! | config file | `<state>/config.toml` | `<state>/config.toml` |
//! | workspaces | `~/.reef/<repo-short>/<ws-id>` | `~/.reef/<repo-short>/<ws-id>` |
//!
//! The `$XDG_RUNTIME_DIR` socket and the `~/.reef` workspace root (#260,
//! ADR 0072) are the defaults only for the default state directory. A
//! daemon given its own state directory keeps its socket and its
//! workspaces (`<state>/repos/<repo-id>/ws/<ws-id>/`) in it, so two daemons
//! on two state directories never contend for either.
//!
//! Everything else lives under the state directory: `daemon.lock`,
//! `daemon.pid`, `reef.sqlite3` (with `-wal` and `-shm`), `logs/`,
//! `repos/<repo-id>/bases/<tree-id>/` (with `<tree-id>.state/` beside each),
//! `repos/<repo-id>/wc/<ws-id>/`, workspaces created before #260 at
//! `repos/<repo-id>/ws/<ws-id>/`, and `stores/<name>/<lockfile-hash>/`.
//!
//! In `config.toml`, unknown keys are errors, durations are humantime's form
//! (`"500ms"`, `"30m"`, `"7d"`, `"1h 30m"`; printed back in the largest exact
//! unit), sizes are an integer number
//! of bytes or a string with a `B`, `KiB`, `MiB`, or `GiB` unit, and relative
//! paths are relative to the state directory.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::io;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reef_lib::error::{Classify, ErrorKind};
use reef_lib::jj::UserSettings;
use reef_lib::jj::settings::{
    Fsmonitor, Identity, SettingsError, SettingsSpec, parse_byte_size, user_settings_from_spec,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub use reef_client::paths::{
    CONFIG_ENV, PathOverrides, SOCKET_ENV, SOCKET_PATH_MAX, STATE_DIR_ENV, Source,
};
use reef_client::paths::{Layered, PathsError, PlatformDefaults, platform_defaults};
pub(crate) use reef_client::{machine_hostname, os_username};

use crate::backend::{BackendChoice, OverlayConfig};
use crate::logging::{DEFAULT_KEEP_DAYS, LOG_FILE_PREFIX, LogOptions};
use crate::model::RepoId;

/// Placeholder for the repository id in `workspace.root`.
pub const REPO_ID_PLACEHOLDER: &str = "<repo-id>";
/// Placeholder for the state directory, allowed only at the start of
/// `workspace.root`.
pub const STATE_PLACEHOLDER: &str = "<state>";
/// Placeholder for the repository id's first [`REPO_SHORT_LEN`] hex
/// characters in `workspace.root` (#260), unique among registered
/// repositories since registration draws ids so.
pub const REPO_SHORT_PLACEHOLDER: &str = "<repo-short>";
/// How many hex characters of the repository id [`REPO_SHORT_PLACEHOLDER`]
/// stands for.
pub const REPO_SHORT_LEN: usize = 8;
/// The directory under the home directory that holds the default state
/// directory's workspaces, `~/.reef` (#260, ADR 0072).
pub const WORKSPACE_BASE_DIR: &str = ".reef";

/// `id`'s first [`REPO_SHORT_LEN`] hex characters, what
/// [`REPO_SHORT_PLACEHOLDER`] stands for.
pub fn repo_short(id: RepoId) -> String {
    let mut hex = id.as_hex();
    hex.truncate(REPO_SHORT_LEN);
    hex
}

/// Every key `config.toml` accepts, by section, in the order
/// [`Config::to_effective_toml`] prints them. A test keeps this in step with
/// [`FileConfig`].
pub const KEYS: &[(&str, &[&str])] = &[
    ("daemon", &["socket", "pid_file"]),
    ("identity", &["name", "email"]),
    ("log", &["keep_days"]),
    (
        "lease",
        &[
            "default",
            "max",
            "grace",
            "restart_grace",
            "heartbeat",
            "tick",
        ],
    ),
    (
        "watcher",
        &[
            "backend",
            "debounce",
            "min_interval",
            "fallback_interval",
            "watched_fallback_interval",
            "narrowed_max_paths",
            "max_concurrent_scans",
            "watchman_threshold_files",
            "watchman_attach_quiet",
            "watchman_attach_defer_max",
            "notify_attach_background",
        ],
    ),
    (
        "workspace",
        &["backend", "root", "fuse_overlayfs", "overlay_nosuid"],
    ),
    ("base_cache", &["max_entries"]),
    (
        "gc",
        &["undo_window", "interval", "git_executable", "reindex_limit"],
    ),
    (
        "backup",
        &["retention", "quiesce_max", "sqlite_pages_per_step"],
    ),
    ("snapshot", &["max_new_file_size"]),
    ("repo", &["auto_register", "allow_foreign_owner"]),
    ("store", &["allow_builds"]),
    (
        "disk",
        &[
            "floor",
            "budget",
            "measure_interval",
            "exclude_from_backups",
        ],
    ),
    (
        "symbols",
        &[
            "enabled",
            "background",
            "workers",
            "max_file_size",
            "max_size",
        ],
    ),
    (
        "history",
        &["enabled", "retention", "max_size", "backfill_operations"],
    ),
    ("evidence", &["retention"]),
    ("artifacts", &["retention", "max_size", "max_object_size"]),
    (
        "session_keys",
        &["lifetime", "max_lifetime", "default_identity"],
    ),
    ("sigstore", &["enabled", "trusted_root"]),
    ("provenance", &["enabled", "compact_after", "retention"]),
    (
        "executor",
        &[
            "default_wall_time",
            "max_wall_time",
            "queue_timeout",
            "max_attempts",
            "max_open_jobs",
            "job_retention",
        ],
    ),
    ("fetch", &["enabled", "timeout"]),
    ("git", &["memory_limit"]),
    (
        "publish",
        &[
            "enabled",
            "remotes",
            "branch_prefix",
            "timeout",
            "github_hosts",
            "gitlab_hosts",
            "landings",
        ],
    ),
    ("ui", &["enabled", "listen"]),
    (
        "remote",
        &[
            "enabled", "listen", "names", "tls_cert", "tls_key", "origin", "push",
        ],
    ),
    ("status_index", &["enabled", "sync_timeout"]),
    ("overlaps", &["max_age"]),
    (
        "build",
        &["limit", "jobs", "nice", "make_jobserver", "cargo_config"],
    ),
    (
        "webhooks",
        &[
            "name",
            "url",
            "secret_file",
            "repos",
            "harnesses",
            "quote",
            "delay",
            "allow_private",
        ],
    ),
];

/// A webhook entry's longest harness name, in bytes (R3.46).
const MAX_HARNESS_BYTES: usize = 64;

/// The metadata database's file name in the state directory.
pub const DB_FILE: &str = "reef.sqlite3";
/// The single-instance lock's file name in the state directory.
pub const LOCK_FILE: &str = "daemon.lock";

/// Every path the daemon uses, resolved and absolute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    /// The state directory.
    pub state_dir: PathBuf,
    /// The Unix socket the API listens on.
    pub socket: PathBuf,
    /// The configuration file; a missing file means defaults.
    pub config_file: PathBuf,
    /// The metadata database, `<state>/reef.sqlite3`.
    pub db: PathBuf,
    /// The single-instance lock, `<state>/daemon.lock`.
    pub lock: PathBuf,
    /// The pid file, `<state>/daemon.pid` unless `daemon.pid_file` says
    /// otherwise, present while the daemon runs.
    pub pid: PathBuf,
    /// The log directory, `<state>/logs`.
    pub logs: PathBuf,
    /// Per-repository state, `<state>/repos`.
    pub repos: PathBuf,
    /// The web UI's launch files, `<state>/ui` (R2.18).
    pub ui: PathBuf,
    /// The remote listener's generated key and certificate, `<state>/remote`
    /// (R2.08).
    pub remote: PathBuf,
    /// The daemon's issuing authority key, `<state>/identity` (R3.03): never
    /// in a backup.
    pub identity: PathBuf,
}

/// One `[[webhooks]]` entry (R3.46, ADR 0120).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookEntry {
    /// The entry's name, `[a-z0-9][a-z0-9-]{0,31}`, unique among entries.
    pub name: String,
    /// Where the daemon posts: `https`, or `http` to a loopback host.
    pub url: String,
    /// The signing secret file: absolute, `0600` or stricter, `whsec_` lines.
    pub secret_file: PathBuf,
    /// Repository ids (16 hex) or registered roots; empty: every repository.
    #[serde(default)]
    pub repos: Vec<String>,
    /// The target's declared harness; empty: any, and none.
    #[serde(default)]
    pub harnesses: Vec<String>,
    /// Ask this runner for a quote before confirmation (PR 3).
    #[serde(default)]
    pub quote: bool,
    /// Wait before the first attempt: 0s to 1h.
    #[serde(default, with = "duration")]
    pub delay: Duration,
    /// Admit private and carrier-grade NAT addresses (never link-local or
    /// cloud metadata).
    #[serde(default)]
    pub allow_private: bool,
}

/// `config.toml` as written, every absent key at its default. The `Option`
/// fields default to a value computed at load; [`Config::effective_file`]
/// fills them in.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct FileConfig {
    /// `[daemon]`.
    pub daemon: DaemonSection,
    /// `[identity]`.
    pub identity: IdentitySection,
    /// `[log]`.
    pub log: LogSection,
    /// `[lease]`.
    pub lease: LeaseSection,
    /// `[watcher]`.
    pub watcher: WatcherSection,
    /// `[workspace]`.
    pub workspace: WorkspaceSection,
    /// `[base_cache]`.
    pub base_cache: BaseCacheSection,
    /// `[gc]`.
    pub gc: GcSection,
    /// `[backup]`.
    pub backup: BackupSection,
    /// `[snapshot]`.
    pub snapshot: SnapshotSection,
    /// `[repo]`.
    pub repo: RepoSection,
    /// `[store]`.
    pub store: StoreSection,
    /// `[disk]` (#272).
    pub disk: DiskSection,
    /// `[symbols]`.
    pub symbols: SymbolsSection,
    /// `[history]`.
    pub history: HistorySection,
    /// `[evidence]` (R3.02).
    pub evidence: EvidenceSection,
    /// `[artifacts]` (R3.02).
    pub artifacts: ArtifactsSection,
    /// `[session_keys]` (R3.03).
    pub session_keys: SessionKeysSection,
    /// `[sigstore]` (R3.42).
    pub sigstore: SigstoreSection,
    /// `[provenance]` (R3.04).
    pub provenance: ProvenanceSection,
    /// `[executor]` (R3.05).
    pub executor: ExecutorSection,
    /// `[publish]` (#258).
    pub publish: PublishSection,
    /// `[fetch]` (#259).
    pub fetch: FetchSection,
    /// `[git]` (R4.14).
    pub git: GitSection,
    /// `[ui]`.
    pub ui: UiSection,
    /// `[remote]`.
    pub remote: RemoteSection,
    /// `[status_index]`.
    pub status_index: StatusIndexSection,
    /// `[overlaps]` (#263).
    pub overlaps: OverlapsSection,
    /// `[build]` (#271).
    pub build: BuildSection,
    /// `[[webhooks]]` (R3.46): runners told of pending instructions.
    pub webhooks: Vec<WebhookEntry>,
}

/// `[daemon]`: where the daemon listens and records its pid.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct DaemonSection {
    /// The socket, below `REEF_SOCKET` and `--socket`. Default: see the
    /// module docs.
    pub socket: Option<PathBuf>,
    /// The pid file. Default `<state>/daemon.pid`.
    pub pid_file: Option<PathBuf>,
}

/// `[identity]`: the author and committer of commits the daemon writes.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct IdentitySection {
    /// Default `reef`.
    pub name: String,
    /// Default `reef@<hostname>`, the full hostname in lowercase.
    pub email: Option<String>,
}

impl Default for IdentitySection {
    fn default() -> Self {
        Self {
            name: "reef".to_owned(),
            email: None,
        }
    }
}

/// `[log]`: the daemon's log file.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct LogSection {
    /// How many daily files of `<state>/logs/daemon.log` to keep, at least 1.
    /// Default 7.
    pub keep_days: u32,
}

impl Default for LogSection {
    fn default() -> Self {
        Self {
            keep_days: DEFAULT_KEEP_DAYS,
        }
    }
}

/// `[lease]`: workspace leases (R1.15).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct LeaseSection {
    /// Lease length when neither the request nor `reef.toml` gives one.
    /// Default 30 minutes; at most [`LeaseSection::max`].
    #[serde(with = "duration")]
    pub default: Duration,
    /// The longest lease a request may ask for. Default 24 hours.
    #[serde(with = "duration")]
    pub max: Duration,
    /// How long after expiry a heartbeat still revives a lease. Default 5
    /// minutes.
    #[serde(with = "duration")]
    pub grace: Duration,
    /// The least time every active lease has left after a daemon start.
    /// Default 5 minutes.
    #[serde(with = "duration")]
    pub restart_grace: Duration,
    /// How often clients should heartbeat. Default 60 seconds.
    #[serde(with = "duration")]
    pub heartbeat: Duration,
    /// How often the daemon looks for expired leases; shorter than
    /// [`LeaseSection::grace`]. Default 10 seconds.
    #[serde(with = "duration")]
    pub tick: Duration,
}

impl Default for LeaseSection {
    fn default() -> Self {
        Self {
            default: Duration::from_mins(30),
            max: Duration::from_hours(24),
            grace: Duration::from_mins(5),
            restart_grace: Duration::from_mins(5),
            heartbeat: Duration::from_secs(60),
            tick: Duration::from_secs(10),
        }
    }
}

/// What triggers snapshots (R1.13, R1.14).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WatcherBackend {
    /// Watchman for repositories above
    /// [`WatcherSection::watchman_threshold_files`] when `watchman` is on
    /// `PATH`, notify otherwise.
    #[default]
    Auto,
    /// The `notify` crate's watcher.
    Notify,
    /// A Watchman subscription.
    Watchman,
}

impl WatcherBackend {
    /// `auto`, `notify`, or `watchman`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Notify => "notify",
            Self::Watchman => "watchman",
        }
    }
}

/// `[watcher]`: filesystem watching and snapshot pacing (R1.13).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct WatcherSection {
    /// Default `auto`.
    pub backend: WatcherBackend,
    /// Quiet time after the last event before a snapshot. Default 500 ms;
    /// shorter than [`WatcherSection::fallback_interval`]. The full scan
    /// after a Linux background attach
    /// ([`WatcherSection::notify_attach_background`]) does not wait for it.
    #[serde(with = "duration")]
    pub debounce: Duration,
    /// The least time between two snapshots of one workspace. Default 1 s.
    #[serde(with = "duration")]
    pub min_interval: Duration,
    /// A workspace with no event for this long is snapshotted anyway, when
    /// it has no working watch (its watch failed, or a Watchman
    /// subscription is not up) or may hold writes no event reported (its
    /// last automatic snapshot failed, or none has run since a daemon
    /// restart, an aborted release, or a move). Default 60 s.
    #[serde(with = "duration")]
    pub fallback_interval: Duration,
    /// The longest a watched workspace goes without a full scan, busy or
    /// idle (R2.23): the backstop for a change no event named, which a
    /// narrowed snapshot or a read from the status index would not see
    /// ([`WatcherSection::narrowed_max_paths`], R1.30), and where such
    /// misses are found and counted. A notify workspace with events gets
    /// its next scheduled snapshot full once its last full scan is older
    /// than this. The scheduler raises it to
    /// [`WatcherSection::fallback_interval`] when it is shorter, so a long
    /// `fallback_interval` alone turns both timers down. Default 10
    /// minutes; at 60 s, the scans of 200 idle 100,000-file workspaces
    /// outran the scan pool (R1.23).
    #[serde(with = "duration")]
    pub watched_fallback_interval: Duration,
    /// A watcher snapshot of a notify workspace scans only the paths
    /// reported since the last snapshot, and everything under them, until
    /// more than this many distinct paths were reported (R1.30, ADR 0026).
    /// Default 1,000; `0` scans every tracked file every time.
    pub narrowed_max_paths: usize,
    /// Scans running at once. Default: the number of CPUs
    /// ([`Config::max_concurrent_scans`]).
    pub max_concurrent_scans: Option<usize>,
    /// Tracked files above which `auto` picks Watchman. Default 50,000.
    pub watchman_threshold_files: u64,
    /// A Watchman workspace's subscription starts only once no workspace
    /// create has started for this long, so Watchman's crawl of it does not
    /// slow the next create's clone (R1.29). Default 2 s; `0s` subscribes
    /// at once.
    #[serde(with = "duration")]
    pub watchman_attach_quiet: Duration,
    /// The longest a new Watchman workspace's subscription waits for that
    /// quiet window, from when it was tracked. Default 10 s; `0s` subscribes
    /// at once.
    #[serde(with = "duration")]
    pub watchman_attach_defer_max: Duration,
    /// On Linux, a created notify workspace's watch attaches after the
    /// create returns, on the watcher's attach thread, and its first
    /// snapshot once the watch is up is a full scan (R1.32, ADR 0028):
    /// inotify adds one watch per directory, about a second for 8,000
    /// directories on a CI runner. That scan starts no sooner than
    /// [`WatcherSection::min_interval`] after the workspace's last snapshot
    /// (or its create), whatever [`WatcherSection::debounce`] is. `false` attaches inside the
    /// create, as before. Read only on Linux; macOS always attaches inline.
    /// Default true.
    pub notify_attach_background: bool,
}

impl Default for WatcherSection {
    fn default() -> Self {
        Self {
            backend: WatcherBackend::Auto,
            debounce: Duration::from_millis(500),
            min_interval: Duration::from_secs(1),
            fallback_interval: Duration::from_secs(60),
            watched_fallback_interval: Duration::from_mins(10),
            narrowed_max_paths: 1000,
            max_concurrent_scans: None,
            watchman_threshold_files: 50_000,
            watchman_attach_quiet: Duration::from_secs(2),
            watchman_attach_defer_max: Duration::from_secs(10),
            notify_attach_background: true,
        }
    }
}

/// `[workspace]`: where and how workspaces are materialized.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct WorkspaceSection {
    /// Default `auto`.
    pub backend: BackendChoice,
    /// The directory holding a repository's workspaces, a template with
    /// [`REPO_ID_PLACEHOLDER`] or [`REPO_SHORT_PLACEHOLDER`] and optionally
    /// a leading [`STATE_PLACEHOLDER`]; see [`Config::workspace_root`].
    /// Default `~/.reef/<repo-short>` for the platform's default state
    /// directory (resolved at load, #260), else
    /// `<state>/repos/<repo-id>/ws`.
    pub root: String,
    /// The `fuse-overlayfs` binary, a path or a name on `PATH`. Default
    /// `fuse-overlayfs`.
    pub fuse_overlayfs: String,
    /// Mount overlays with `nosuid`. Default false.
    pub overlay_nosuid: bool,
}

impl WorkspaceSection {
    /// The overlay backends' settings (R1.09).
    pub fn overlay(&self) -> OverlayConfig {
        OverlayConfig {
            fuse_overlayfs: self.fuse_overlayfs.clone(),
            nosuid: self.overlay_nosuid,
        }
    }
}

impl Default for WorkspaceSection {
    fn default() -> Self {
        Self {
            backend: BackendChoice::Auto,
            root: format!("{STATE_PLACEHOLDER}/repos/{REPO_ID_PLACEHOLDER}/ws"),
            fuse_overlayfs: "fuse-overlayfs".to_owned(),
            overlay_nosuid: false,
        }
    }
}

/// `[base_cache]`: materialized base trees (R1.02, R1.17).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct BaseCacheSection {
    /// Entries GC keeps per repository, at least 1. Default 8.
    pub max_entries: usize,
}

impl Default for BaseCacheSection {
    fn default() -> Self {
        Self { max_entries: 8 }
    }
}

/// `[gc]`: garbage collection (R1.17) and its timer (#95).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct GcSection {
    /// Operations and released workspaces younger than this are kept.
    /// Default 7 days.
    #[serde(with = "duration")]
    pub undo_window: Duration,
    /// How often the daemon runs GC by itself, over every repository.
    /// Default 1 day; `0s` turns it off; otherwise at least 1 hour.
    #[serde(with = "duration")]
    pub interval: Duration,
    /// The `git` binary GC runs. Default `git`.
    pub git_executable: String,
    /// Default 100,000.
    pub reindex_limit: u64,
}

impl Default for GcSection {
    fn default() -> Self {
        Self {
            undo_window: Duration::from_hours(7 * 24),
            interval: Duration::from_hours(24),
            git_executable: "git".to_owned(),
            reindex_limit: 100_000,
        }
    }
}

/// `[backup]`: local backups (R1.18).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct BackupSection {
    /// How long after a backup GC keeps what it references. Default 30
    /// days.
    #[serde(with = "duration")]
    pub retention: Duration,
    /// A quiesce resumes by itself after this long. Default 60 s.
    #[serde(with = "duration")]
    pub quiesce_max: Duration,
    /// SQLite pages copied per backup step, at least 1. Default 256.
    pub sqlite_pages_per_step: u32,
}

impl Default for BackupSection {
    fn default() -> Self {
        Self {
            retention: Duration::from_hours(30 * 24),
            quiesce_max: Duration::from_secs(60),
            sqlite_pages_per_step: 256,
        }
    }
}

/// `[snapshot]`: what snapshots track.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct SnapshotSection {
    /// The largest new file a snapshot starts tracking; zero means no
    /// limit. Default 1 MiB.
    pub max_new_file_size: ByteSize,
}

impl Default for SnapshotSection {
    fn default() -> Self {
        Self {
            max_new_file_size: ByteSize(1 << 20),
        }
    }
}

/// `[repo]`: how the CLI treats repositories it has not seen (R1.25).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct RepoSection {
    /// A command given a path in no registered repository registers it
    /// (initializing jj alongside a plain git checkout) and retries once.
    /// Default true; `--no-register` turns it off for one command.
    pub auto_register: bool,
    /// Registration accepts a repository whose `.jj` or `.git` another user
    /// owns (RX.01, S-02). Default false: only the daemon's euid, or under
    /// `sudo` the `SUDO_UID`, as git's `safe.directory` has it. Read by the
    /// daemon.
    pub allow_foreign_owner: bool,
}

impl Default for RepoSection {
    fn default() -> Self {
        Self {
            auto_register: true,
            allow_foreign_owner: false,
        }
    }
}

/// `[store]`: what the daemon does with stores (RX.01, S-03).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct StoreSection {
    /// `Stores.Build` runs a repository's declared build command. Default
    /// true; false refuses every build with `PermissionDenied`.
    pub allow_builds: bool,
}

impl Default for StoreSection {
    fn default() -> Self {
        Self { allow_builds: true }
    }
}

/// `[disk]`: disk accounting, the free-space floor and the budget (#272,
/// ADR 0076; `docs/disk.md`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct DiskSection {
    /// Free space under which creates and store builds are refused, per
    /// volume. Default `auto`: the larger of 20 GiB and 5% of the volume.
    /// `"0"` turns the floor off.
    pub floor: DiskAmount,
    /// What Reef may hold before it warns: workspaces, bases, stores and
    /// its state. Default `auto`: 25% of the workspace root's volume. `"0"`
    /// turns it off. Never refuses anything.
    pub budget: DiskAmount,
    /// The least time between two background walks of a workspace written
    /// to since its last. Default 5 minutes; from 1 minute to 24 hours.
    #[serde(with = "duration")]
    pub measure_interval: Duration,
    /// macOS: mark the default workspace root, the base cache and the
    /// stores excluded from Time Machine, once each. Default true.
    pub exclude_from_backups: bool,
}

impl Default for DiskSection {
    fn default() -> Self {
        Self {
            floor: DiskAmount::Auto,
            budget: DiskAmount::Auto,
            measure_interval: Duration::from_mins(5),
            exclude_from_backups: true,
        }
    }
}

/// `[disk] floor` and `budget`: `auto`, or a size (0 for none).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskAmount {
    /// Computed from the volume's size.
    Auto,
    /// This many bytes; 0 for none.
    Bytes(ByteSize),
}

impl DiskAmount {
    /// The bytes on a volume of `total` bytes, with `auto` as `auto(total)`.
    pub fn resolve(self, total: u64, auto: impl FnOnce(u64) -> u64) -> u64 {
        match self {
            Self::Auto => auto(total),
            Self::Bytes(bytes) => bytes.0,
        }
    }
}

impl fmt::Display for DiskAmount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Bytes(bytes) => bytes.fmt(f),
        }
    }
}

impl Serialize for DiskAmount {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for DiskAmount {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = DiskAmount;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("\"auto\", a number of bytes, or a size such as \"20GiB\"")
            }

            fn visit_u64<E: serde::de::Error>(self, bytes: u64) -> Result<DiskAmount, E> {
                Ok(DiskAmount::Bytes(ByteSize(bytes)))
            }

            fn visit_i64<E: serde::de::Error>(self, bytes: i64) -> Result<DiskAmount, E> {
                u64::try_from(bytes)
                    .map(|bytes| DiskAmount::Bytes(ByteSize(bytes)))
                    .map_err(|_| E::custom("a size cannot be negative"))
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<DiskAmount, E> {
                if text == "auto" {
                    return Ok(DiskAmount::Auto);
                }
                parse_byte_size(text)
                    .map(|bytes| DiskAmount::Bytes(ByteSize(bytes)))
                    .map_err(E::custom)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// `[symbols]`: the symbol index (R2.14, ADR 0042).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct SymbolsSection {
    /// The index runs. False: no background work, no database file, and
    /// the `SymbolService` RPCs fail with `SYMBOLS_DISABLED`. Default true.
    pub enabled: bool,
    /// New snapshots' and edits' trees are indexed without being asked.
    /// Default true.
    pub background: bool,
    /// Extraction threads, at low priority; 0 means a quarter of the cores,
    /// from 1 to 4. Default 0; at most 64.
    pub workers: usize,
    /// Larger files are skipped, and uploads for them rejected. Default
    /// 1 MiB; from 1 KiB to 16 MiB.
    pub max_file_size: ByteSize,
    /// The index's size per repository that GC evicts down to, never
    /// evicting what live trees use. Default 2 GiB; at least 64 MiB.
    pub max_size: ByteSize,
}

impl Default for SymbolsSection {
    fn default() -> Self {
        Self {
            enabled: true,
            background: true,
            workers: 0,
            max_file_size: ByteSize(1 << 20),
            max_size: ByteSize(2 << 30),
        }
    }
}

impl SymbolsSection {
    /// The extraction threads to run: `workers`, or a quarter of `cores`
    /// from 1 to 4.
    pub fn worker_count(&self, cores: usize) -> usize {
        if self.workers == 0 {
            (cores / 4).clamp(1, 4)
        } else {
            self.workers
        }
    }
}

/// `[history]`: the history index (R2.16, ADR 0044).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct HistorySection {
    /// The index runs. False: no background work, no database file, and
    /// `QueryChanges` fails with `HISTORY_DISABLED`. Default true.
    pub enabled: bool,
    /// Changes whose last activity, landing and end are all older than
    /// this are deleted by GC, unless still open with recent activity.
    /// Default 90 days; from 1 day to 10 years.
    #[serde(with = "duration")]
    pub retention: Duration,
    /// The index's size per repository that GC deletes the oldest changes
    /// down to. Default 512 MiB; at least 16 MiB.
    pub max_size: ByteSize,
    /// Operations a new or recreated index reads back through the log;
    /// 0 for none. Default 100,000.
    pub backfill_operations: u64,
}

impl Default for HistorySection {
    fn default() -> Self {
        Self {
            enabled: true,
            retention: Duration::from_hours(90 * 24),
            max_size: ByteSize(512 << 20),
            backfill_operations: 100_000,
        }
    }
}

/// `[evidence]`: evidence retention (R3.02, ADR 0056).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct EvidenceSection {
    /// Evidence that is not on live work (`trunk() | bookmarks() |
    /// working_copies() | mutable()`, or a change linked to it) is deleted
    /// by GC this long after it was first added, and never before
    /// `keep_newer`. `0s` keeps all evidence. Default 90 days; `0s`, or
    /// from 1 day to 10 years.
    #[serde(with = "duration")]
    pub retention: Duration,
}

impl Default for EvidenceSection {
    fn default() -> Self {
        Self {
            retention: Duration::from_hours(90 * 24),
        }
    }
}

/// `[artifacts]`: the artifact store (R3.02, ADR 0056).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct ArtifactsSection {
    /// Artifacts named only by evidence that is not on live work are
    /// collected this long after they were last used, and never before
    /// `keep_newer`. `0s`: never by age. Default 30 days; `0s`, or from 1
    /// day to 10 years.
    #[serde(with = "duration")]
    pub retention: Duration,
    /// The store's size per repository that GC collects down to, never
    /// collecting what evidence on live work names or what is newer than
    /// the undo window. A target, not a quota: uploads are never refused
    /// for it. Default 10 GiB; at least 64 MiB.
    pub max_size: ByteSize,
    /// The largest artifact an upload accepts. Default 1 GiB; from 1 KiB to
    /// 64 GiB.
    pub max_object_size: ByteSize,
}

impl Default for ArtifactsSection {
    fn default() -> Self {
        Self {
            retention: Duration::from_hours(30 * 24),
            max_size: ByteSize(10 << 30),
            max_object_size: ByteSize(1 << 30),
        }
    }
}

/// `[session_keys]`: the session keys the daemon's authority certifies
/// (R3.03, ADR 0057). Unrelated to `[identity]`, which names the daemon as
/// a committer: operator identities are `reef identity`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct SessionKeysSection {
    /// A session key's life when the request names none. Default 1 hour;
    /// from 5 minutes to `max_lifetime`.
    #[serde(with = "duration")]
    pub lifetime: Duration,
    /// The longest life a request may ask for. Default 24 hours; from 5
    /// minutes (what `reef evidence add` asks for) to 7 days.
    #[serde(with = "duration")]
    pub max_lifetime: Duration,
    /// The operator identity socket requests use when they name none: a
    /// live `person` identity's name. Empty, the default, means the one
    /// the daemon created at its first start. One that names no live
    /// person identity stops the daemon from starting.
    pub default_identity: String,
}

impl Default for SessionKeysSection {
    fn default() -> Self {
        Self {
            lifetime: Duration::from_hours(1),
            max_lifetime: Duration::from_hours(24),
            default_identity: String::new(),
        }
    }
}

/// `[sigstore]`: Sigstore keyless session keys (R3.42, ADR 0066). The daemon
/// verifies keyless bundles offline against a trusted root and never
/// fetches anything.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct SigstoreSection {
    /// Register keyless keys and read them. False refuses registration
    /// (`SIGSTORE_UNAVAILABLE`) and reads every keyless key as invalid.
    /// Default true.
    pub enabled: bool,
    /// An absolute path to a `trusted_root.json` (a private Sigstore
    /// deployment, or a root newer than this build), read at start. Empty,
    /// the default: the public-good root Reef ships.
    pub trusted_root: String,
}

impl Default for SigstoreSection {
    fn default() -> Self {
        Self {
            enabled: true,
            trusted_root: String::new(),
        }
    }
}

/// `[provenance]`: provenance records (R3.04, ADR 0058).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct ProvenanceSection {
    /// Record signed provenance for every commit the daemon records for a
    /// workspace. False records nothing, issues no held key, and refuses
    /// declarations; records already stored stay readable. Default true.
    pub enabled: bool,
    /// Records older than this are compacted by GC: of each run of a
    /// session's records of one change under one context, only the first
    /// and the last are kept, and any of a visible commit. `0s` never
    /// compacts. Default 7 days; `0s`, or from 1 day to 10 years.
    #[serde(with = "duration")]
    pub compact_after: Duration,
    /// Records of a change with no visible commit are deleted by GC this
    /// long after they were recorded; a visible change's are kept. `0s`
    /// keeps them all. Default 90 days; `0s`, or from 1 day to 10 years.
    #[serde(with = "duration")]
    pub retention: Duration,
}

impl Default for ProvenanceSection {
    fn default() -> Self {
        Self {
            enabled: true,
            compact_after: Duration::from_hours(7 * 24),
            retention: Duration::from_hours(90 * 24),
        }
    }
}

/// `[executor]`: the executor protocol's job queue (R3.05, ADR 0059).
/// Nothing turns it off: the daemon runs nothing, and an idle queue costs
/// nothing.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct ExecutorSection {
    /// A job's wall time per attempt when its request sets none. Default 30
    /// minutes; from 1 second to `max_wall_time`.
    #[serde(with = "duration")]
    pub default_wall_time: Duration,
    /// The longest wall time a request may ask for. Default 6 hours; from 1
    /// minute to 7 days.
    #[serde(with = "duration")]
    pub max_wall_time: Duration,
    /// How long a job may wait unclaimed when its request sets no timeout.
    /// Default 1 hour; from 1 minute to 7 days.
    #[serde(with = "duration")]
    pub queue_timeout: Duration,
    /// Attempts before a job whose claims keep lapsing expires. Default 3;
    /// from 1 to 10.
    pub max_attempts: u32,
    /// Queued and running jobs across the daemon; a submission past it is
    /// refused, never evicting. Default 1,000; from 1 to 100,000.
    pub max_open_jobs: u32,
    /// Finished jobs are deleted by GC this long after they finished,
    /// never before `[gc] keep_newer`; their evidence stays, under its own
    /// retention. `0s` keeps them. Default 30 days; `0s`, or from 1 day to
    /// 10 years.
    #[serde(with = "duration")]
    pub job_retention: Duration,
}

impl Default for ExecutorSection {
    fn default() -> Self {
        Self {
            default_wall_time: Duration::from_mins(30),
            max_wall_time: Duration::from_hours(6),
            queue_timeout: Duration::from_hours(1),
            max_attempts: 3,
            max_open_jobs: 1000,
            job_retention: Duration::from_hours(30 * 24),
        }
    }
}

/// `[publish]`: publishing changes to git remotes (#258, ADR 0070).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct PublishSection {
    /// `false` refuses every publish. Default `true`.
    pub enabled: bool,
    /// The git remotes a publish may push to; empty allows every remote the
    /// repository configures. Default empty.
    pub remotes: Vec<String>,
    /// The prefix of a published change's default branch. Default `reef/`;
    /// empty for none.
    pub branch_prefix: String,
    /// How long a request waits for the push. Default 5 minutes; from 10
    /// seconds to 1 hour.
    #[serde(with = "duration")]
    pub timeout: Duration,
    /// Self-hosted hosts treated as GitHub for the pull-request hint.
    pub github_hosts: Vec<String>,
    /// Self-hosted hosts treated as GitLab for the pull-request hint.
    pub gitlab_hosts: Vec<String>,
    /// `false` turns off pushing landed history only (R3.17): destinations
    /// whose policy says `[landing] push` still land, and read `disabled`.
    /// Default `true`; `enabled = false` turns those pushes off too.
    pub landings: bool,
}

impl Default for PublishSection {
    fn default() -> Self {
        Self {
            enabled: true,
            remotes: Vec::new(),
            branch_prefix: reef_lib::jj::push::DEFAULT_BRANCH_PREFIX.to_owned(),
            timeout: Duration::from_mins(5),
            github_hosts: Vec::new(),
            gitlab_hosts: Vec::new(),
            landings: true,
        }
    }
}

impl PublishSection {
    /// The first invalid key and why.
    fn invalid(&self) -> Option<(&'static str, String)> {
        if let Some(remote) = self
            .remotes
            .iter()
            .find(|name| reef_lib::jj::push::check_remote(name).is_err())
        {
            return Some((
                "publish.remotes",
                format!("{remote:?} is not a git remote name"),
            ));
        }
        if let Err(reason) = reef_lib::jj::push::check_branch_prefix(&self.branch_prefix) {
            return Some((
                "publish.branch_prefix",
                format!("{:?} is {reason}", self.branch_prefix),
            ));
        }
        if !(Duration::from_secs(10)..=Duration::from_hours(1)).contains(&self.timeout) {
            return Some(("publish.timeout", "must be from 10s to 1h".to_owned()));
        }
        let host_ok = |host: &String| {
            !host.is_empty()
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
        };
        for (key, hosts) in [
            ("publish.github_hosts", &self.github_hosts),
            ("publish.gitlab_hosts", &self.gitlab_hosts),
        ] {
            if let Some(host) = hosts.iter().find(|host| !host_ok(host)) {
                return Some((key, format!("{host:?} is not a host name")));
            }
        }
        None
    }
}

/// `[fetch]`: fetching branches from git remotes (#259, ADR 0071).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct FetchSection {
    /// `false` refuses every fetch; `reef rebase` then needs `--no-fetch`.
    /// Default `true`.
    pub enabled: bool,
    /// How long a request waits for git. Default 2 minutes; from 10 seconds
    /// to 1 hour.
    #[serde(with = "duration")]
    pub timeout: Duration,
}

impl Default for FetchSection {
    fn default() -> Self {
        Self {
            enabled: true,
            timeout: Duration::from_mins(2),
        }
    }
}

impl FetchSection {
    /// The first invalid key and why.
    fn invalid(&self) -> Option<(&'static str, String)> {
        if !(Duration::from_secs(10)..=Duration::from_hours(1)).contains(&self.timeout) {
            return Some(("fetch.timeout", "must be from 10s to 1h".to_owned()));
        }
        None
    }
}

/// `[git]`: the git a fetch or push runs (R4.14, ADR 0070). Its time limits
/// are `[publish] timeout` and `[fetch] timeout`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct GitSection {
    /// The most memory git and what it starts may hold before all of it is
    /// ended. Default three quarters of what the daemon may use: the
    /// machine's memory, or on Linux its cgroup's limit where that is lower.
    /// It stops a runaway, not a large push. At least 64 MiB.
    pub memory_limit: ByteSize,
}

impl Default for GitSection {
    fn default() -> Self {
        Self {
            memory_limit: default_memory_limit(crate::build::machine_memory()),
        }
    }
}

/// `[git] memory_limit` when the daemon may use `memory` bytes.
fn default_memory_limit(memory: u64) -> ByteSize {
    ByteSize((memory / 4 * 3) >> 20 << 20)
}

/// `[build] jobs`: how many jobs the machine runs at once for every
/// workspace's builds together (#271, ADR 0074).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BuildJobs {
    /// The smaller of the logical cores and the memory in GiB ÷ 2, at
    /// least 1.
    #[default]
    Auto,
    /// A fixed count, from 1 to 1,024.
    Count(u32),
}

impl BuildJobs {
    /// The largest fixed count.
    pub const MAX: u32 = 1024;

    /// The count for a machine with `cores` logical cores and `memory`
    /// bytes of memory.
    pub fn resolve(self, cores: usize, memory: u64) -> u32 {
        match self {
            Self::Count(count) => count,
            Self::Auto => {
                // Rounded to the nearest GiB first: Linux's MemTotal is
                // below the machine's nominal size.
                let by_memory = ((memory + (1 << 29)) >> 30) / 2;
                let cores = u64::try_from(cores).unwrap_or(u64::MAX);
                u32::try_from(cores.min(by_memory).max(1)).unwrap_or(Self::MAX)
            }
        }
    }
}

impl Serialize for BuildJobs {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Auto => serializer.serialize_str("auto"),
            Self::Count(count) => serializer.serialize_u32(*count),
        }
    }
}

impl<'de> Deserialize<'de> for BuildJobs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Text(String),
            Count(i64),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Text(text) if text == "auto" => Ok(Self::Auto),
            Raw::Text(text) => Err(serde::de::Error::custom(format!(
                "{text:?} is not \"auto\" or a number"
            ))),
            Raw::Count(count) => u32::try_from(count)
                .ok()
                .filter(|count| (1..=Self::MAX).contains(count))
                .map(Self::Count)
                .ok_or_else(|| {
                    serde::de::Error::custom(format!("{count} must be from 1 to {}", Self::MAX))
                }),
        }
    }
}

/// `[build]`: the machine-wide build limit (#271, ADR 0074): the daemon's
/// jobserver for cargo, job counts for tools without one, the priority of
/// `reef ws run` commands and store builds, and a cargo configuration
/// above the workspaces.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct BuildSection {
    /// The limit applies. False: no jobserver, no job counts, no priority
    /// change and no cargo file. Default true.
    pub limit: bool,
    /// The machine's job count. Default `"auto"`. A change takes effect at
    /// the next daemon start.
    pub jobs: BuildJobs,
    /// The niceness `reef ws run` commands and store builds run at, never
    /// lowering one already higher; 0 for none. Default 10; at most 19.
    pub nice: u32,
    /// Also hand the jobserver to `make` as `MAKEFLAGS`. Only for a `make`
    /// that is GNU make 4.4 or later, which the daemon checks at start.
    /// Default false.
    pub make_jobserver: bool,
    /// Write `~/.reef/.cargo/config.toml` with the job counts for cargo
    /// commands Reef did not start; only under the default workspace root.
    /// Default true.
    pub cargo_config: bool,
}

impl Default for BuildSection {
    fn default() -> Self {
        Self {
            limit: true,
            jobs: BuildJobs::Auto,
            nice: 10,
            make_jobserver: false,
            cargo_config: true,
        }
    }
}

/// `[status_index]`: the incremental status index (R2.23, ADR 0048).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct StatusIndexSection {
    /// Reads that snapshot a workspace first answer from the index: no
    /// snapshot when nothing changed, a snapshot of the changed paths
    /// otherwise. False: they snapshot with a full scan, as before R2.23
    /// (source `snapshot`); the journal still narrows watcher snapshots.
    /// Default true.
    pub enabled: bool,
    /// How long a read waits for the watcher to confirm it has seen every
    /// earlier write before it walks the tree instead. Default 1 s; from
    /// 10 ms to 60 s.
    #[serde(with = "duration")]
    pub sync_timeout: Duration,
}

impl Default for StatusIndexSection {
    fn default() -> Self {
        Self {
            enabled: true,
            sync_timeout: Duration::from_secs(1),
        }
    }
}

/// `[overlaps]`: which other open changes a workspace's status names as
/// changing its paths (#263, ADR 0079).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct OverlapsSection {
    /// How recently an open change no active workspace is on must have
    /// been written to count: a released workspace's unlanded change, the
    /// root checkout's, a fetched one. Active workspaces' changes always
    /// count. Default 7 days; `0s` counts active workspaces' only.
    #[serde(with = "duration")]
    pub max_age: Duration,
}

impl Default for OverlapsSection {
    fn default() -> Self {
        Self {
            max_age: Duration::from_hours(24 * 7),
        }
    }
}

/// `[ui]`: the web UI's loopback listener (R2.18, ADR 0047).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct UiSection {
    /// `reef ui` works. False: `CreateWebSession` fails with
    /// `WEB_UI_DISABLED` and nothing is ever bound. Default true.
    pub enabled: bool,
    /// Where the listener binds, at the first `reef ui`, or with a port that
    /// is not 0 and a passkey registered, at start (#346): `127.0.0.1:<port>`
    /// or `[::1]:<port>`, either meaning both loopback families on that
    /// port, served as `http://<a name of this run>.reef.localhost:<port>`;
    /// port 0 for one the kernel picks at every start, whose origin a policy
    /// cannot pin. Default
    /// `127.0.0.1:17333` ([`DEFAULT_UI_PORT`]) in the default state
    /// directory, `127.0.0.1:0` in any other.
    pub listen: String,
}

/// The web UI's port for a daemon in the default state directory (#346,
/// ADR 0094): outside the ephemeral ranges, so that the web UI's origin,
/// which a policy's `[passkeys]` pins, survives a restart. Any other state
/// directory's daemon (a test's, a scratch one) leaves the port to the
/// kernel, so that two daemons never contend for it.
pub const DEFAULT_UI_PORT: u16 = 17333;

impl Default for UiSection {
    fn default() -> Self {
        Self {
            enabled: true,
            listen: "127.0.0.1:0".to_owned(),
        }
    }
}

impl UiSection {
    /// The port of `listen`, or why `listen` is refused: only the loopback
    /// addresses `localhost` reaches will do.
    pub fn listen_port(&self) -> Result<u16, String> {
        let listen = &self.listen;
        match listen.parse::<std::net::SocketAddr>() {
            Ok(addr)
                if addr.ip() == std::net::Ipv4Addr::LOCALHOST
                    || addr.ip() == std::net::Ipv6Addr::LOCALHOST =>
            {
                Ok(addr.port())
            }
            Ok(addr) if addr.ip().is_loopback() => Err(format!(
                "{listen:?} is not reached by `localhost`, where the web UI is served; use 127.0.0.1:<port> or [::1]:<port>, either of which binds both"
            )),
            _ => Err(format!(
                "{listen:?} must be a loopback IP address with a port, such as 127.0.0.1:0; the web UI listens on loopback only, and `[remote]` serves other hosts"
            )),
        }
    }
}

/// `[remote]`: the remote listener (R2.08, ADR 0049), a TLS port serving
/// the API and the web UI to callers holding a token.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct RemoteSection {
    /// Serve it; `--remote` turns it on for one run. Default false.
    pub enabled: bool,
    /// The address it binds: an IP and a port, 0 for one the kernel picks.
    /// Default `0.0.0.0:7470`.
    pub listen: String,
    /// The DNS names or IP literals clients use: what the `Host` check
    /// accepts besides IP literals, and the generated certificate's subject
    /// alternative names. Empty: the machine's host name.
    pub names: Vec<String>,
    /// A PEM certificate chain, leaf first; with `tls_key`, replaces the
    /// generated certificate. Empty: generated.
    pub tls_cert: String,
    /// `tls_cert`'s private key (PKCS#8, SEC1 or PKCS#1 PEM).
    pub tls_key: String,
    /// The one address a phone opens (R3.40), such as
    /// `https://mac.example.ts.net:7470`: where devices are paired and their
    /// tokens work. `https`, and a host in `names`. Empty: no pairing.
    pub origin: String,
    /// Whether a paired device may subscribe to Web Push (R3.40). Default
    /// true; false refuses subscriptions, deletes the rows and stops the
    /// sender.
    pub push: bool,
}

impl Default for RemoteSection {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: "0.0.0.0:7470".to_owned(),
            names: Vec::new(),
            tls_cert: String::new(),
            tls_key: String::new(),
            origin: String::new(),
            push: true,
        }
    }
}

impl RemoteSection {
    /// `listen` as an address, if it parses.
    pub fn listen_addr(&self) -> Option<std::net::SocketAddr> {
        self.listen.parse().ok()
    }

    /// `origin`, if it is set and parses.
    pub fn origin(&self) -> Option<reef_policy::Origin> {
        reef_policy::Origin::parse(&self.origin).ok()
    }

    /// Why `origin` is invalid; `None` when empty or valid.
    fn invalid_origin(&self) -> Option<String> {
        if self.origin.is_empty() {
            return None;
        }
        let because = |reason: &str| {
            Some(format!(
                "{:?} must be the address a phone opens, such as https://mac.example:7470: {reason}",
                self.origin
            ))
        };
        let origin = match reef_policy::Origin::parse(&self.origin) {
            Ok(origin) => origin,
            Err(reason) => return because(reason),
        };
        if !self.origin.starts_with("https://") {
            return because("it does not start with https://");
        }
        let host = origin.host();
        let local = reef_policy::origin::LOCAL_HOST;
        if host
            .strip_suffix(local)
            .is_some_and(|under| under.is_empty() || under.ends_with('.'))
        {
            return because("that host is the local web UI's, whose passkeys are its own");
        }
        if !self
            .names
            .iter()
            .any(|name| name.eq_ignore_ascii_case(host))
        {
            return because("its host is not in remote.names");
        }
        None
    }

    /// Why `[remote]` is invalid, as `(key, reason)`; `None` when valid.
    fn invalid(&self) -> Option<(&'static str, String)> {
        if self.listen_addr().is_none() {
            return Some((
                "remote.listen",
                format!(
                    "{:?} must be an IP address with a port, such as 0.0.0.0:7470 or [::]:7470",
                    self.listen
                ),
            ));
        }
        if let Some(name) = self.names.iter().find(|name| !valid_remote_name(name)) {
            return Some((
                "remote.names",
                format!("{name:?} is not a DNS name or an IP address"),
            ));
        }
        if self.tls_cert.is_empty() != self.tls_key.is_empty() {
            let key = if self.tls_cert.is_empty() {
                "remote.tls_cert"
            } else {
                "remote.tls_key"
            };
            return Some((
                key,
                "must be set with remote.tls_cert and remote.tls_key both, or neither".to_owned(),
            ));
        }
        for (key, value) in [
            ("remote.tls_cert", &self.tls_cert),
            ("remote.tls_key", &self.tls_key),
        ] {
            if !value.is_empty() && !Path::new(value).is_absolute() {
                return Some((key, format!("{value:?} must be an absolute path")));
            }
        }
        self.invalid_origin()
            .map(|reason| ("remote.origin", reason))
    }
}

/// Whether `name` is an IP address, or a DNS name: dot-separated labels of
/// ASCII letters, digits and `-`, not starting or ending with `-`, at most
/// 63 bytes each and 253 in all.
pub(crate) fn valid_remote_name(name: &str) -> bool {
    if name.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    let name = name.strip_suffix('.').unwrap_or(name);
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// A size in bytes. Read from an integer or a string such as `"1MiB"`
/// ([`parse_byte_size`]); written as a string in the largest exact unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ByteSize(pub u64);

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes = self.0;
        for (unit, name) in [(1 << 30, "GiB"), (1 << 20, "MiB"), (1 << 10, "KiB")] {
            if bytes != 0 && bytes.is_multiple_of(unit) {
                return write!(f, "{}{name}", bytes / unit);
            }
        }
        write!(f, "{bytes}B")
    }
}

impl Serialize for ByteSize {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = ByteSize;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a number of bytes or a size such as \"1MiB\"")
            }

            fn visit_u64<E: serde::de::Error>(self, bytes: u64) -> Result<ByteSize, E> {
                Ok(ByteSize(bytes))
            }

            fn visit_i64<E: serde::de::Error>(self, bytes: i64) -> Result<ByteSize, E> {
                u64::try_from(bytes)
                    .map(ByteSize)
                    .map_err(|_| E::custom("a size cannot be negative"))
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<ByteSize, E> {
                parse_byte_size(text).map(ByteSize).map_err(E::custom)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// Durations in `config.toml`: read by `humantime-serde`, written in the
/// largest exact unit (`"30m"`, `"24h"`, `"7d"`) so the file stays readable.
mod duration {
    use std::time::Duration;

    use serde::{Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        value: &Duration,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&super::format_duration(*value))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Duration, D::Error> {
        humantime_serde::deserialize(deserializer)
    }
}

/// `value` in the largest unit that divides it exactly, as the README writes
/// the defaults: `"500ms"`, `"60s"`, `"30m"`, `"24h"`, `"7d"` (minutes only
/// above 60 seconds, days only above 24 hours). humantime parses every form.
pub fn format_duration(value: Duration) -> String {
    const MS: u128 = 1_000_000;
    const SEC: u128 = 1_000 * MS;
    const MIN: u128 = 60 * SEC;
    const HOUR: u128 = 60 * MIN;
    const DAY: u128 = 24 * HOUR;
    let nanos = value.as_nanos();
    if nanos == 0 {
        return "0s".to_owned();
    }
    if nanos.is_multiple_of(DAY) && nanos > DAY {
        return format!("{}d", nanos / DAY);
    }
    for (unit, name, above) in [
        (HOUR, "h", 0),
        (MIN, "m", MIN),
        (SEC, "s", 0),
        (MS, "ms", 0),
        (1_000, "us", 0),
    ] {
        if nanos.is_multiple_of(unit) && nanos > above {
            return format!("{}{name}", nanos / unit);
        }
    }
    format!("{nanos}ns")
}

/// The host and user jj records on every operation the daemon writes. Not
/// configurable in Phase 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperationIdentity {
    /// The machine's hostname, `operation.hostname`.
    pub hostname: String,
    /// The OS user the daemon runs as, `operation.username`.
    pub username: String,
}

/// Where the state directory and the config file came from, for
/// `reef config show`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Origin {
    /// The layer that chose [`Paths::state_dir`].
    pub state_dir: Source,
    /// The layer that chose [`Paths::config_file`].
    pub config_file: Source,
    /// Whether the config file existed and was read.
    pub config_file_read: bool,
}

/// Fully resolved, validated configuration.
#[derive(Clone, Debug)]
pub struct Config {
    /// Where everything lives.
    pub paths: Paths,
    /// `config.toml` as read, defaults filled in.
    pub file: FileConfig,
    /// The effective `[identity]`: the default email computed.
    pub identity: Identity,
    /// The host and user recorded on operations.
    pub operation: OperationIdentity,
    /// Logging for [`crate::run_main`]: the log file and `log.keep_days`.
    /// The binary adds the filter and format from `REEF_LOG*`;
    /// [`crate::Daemon::start`] installs no subscriber.
    pub log: LogOptions,
    /// The layer each `section.key` came from, for every key in [`KEYS`].
    pub sources: BTreeMap<String, Source>,
    /// Where the state directory and config file came from.
    pub origin: Origin,
    /// Subscription limits (R2.09). Not a configuration-file key and not
    /// in `config show`: set here by tests only.
    pub subscribe: crate::subscribe::Limits,
    /// Presence limits (R2.10). Not a configuration-file key and not in
    /// `config show`: set here by tests only.
    pub presence: crate::presence::Limits,
    /// The GC timer's delays (#95). Not a configuration-file key and not in
    /// `config show`: set here by tests only.
    pub gc_timer: crate::maintenance::timer::Limits,
    /// The program git runs under, instead of the `reef` beside the daemon.
    /// Not a configuration-file key and not in `config show`: set here by
    /// tests only.
    pub git_guard: Option<PathBuf>,
    /// The web listener's limits (R2.18). Not a configuration-file key and
    /// not in `config show`: set here by tests only.
    pub web: crate::web::Limits,
    /// The remote listener's limits (R2.08). Not a configuration-file key
    /// and not in `config show`: set here by tests only.
    pub remote_limits: crate::remote::Limits,
    /// How often the build limit checks its jobserver's tokens and its
    /// cargo file (#271): 5 s. Not a configuration-file key and not in
    /// `config show`: set here by tests only.
    pub build_interval: Duration,
    /// `--remote`: serve the remote listener for this run, whatever
    /// `[remote] enabled` says (R2.08).
    pub remote_flag: bool,
    /// `~/.reef` when `workspace.root` is the default state directory's
    /// default (#260): Reef's own directory, kept `0700` and owned by the
    /// daemon's user as the state directory is (S-185). `None` for a
    /// configured root or another state directory.
    pub workspace_base: Option<PathBuf>,
}

/// Failure to resolve the configuration.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// No home directory to put the default state directory under.
    #[error("cannot find the home directory for the default state directory; set {STATE_DIR_ENV}")]
    NoHome,
    /// The socket path does not fit in `sockaddr_un`.
    #[error(
        "socket path {} is {} bytes; the limit is {max}. Set {SOCKET_ENV} or use a shorter state directory",
        path.display(),
        path.as_os_str().len()
    )]
    SocketPathTooLong {
        /// The path.
        path: PathBuf,
        /// [`SOCKET_PATH_MAX`].
        max: usize,
    },
    /// A relative path could not be made absolute.
    #[error("resolve {}", path.display())]
    Io {
        /// The path as given.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// The config file exists but could not be read.
    #[error("read the configuration file {}", path.display())]
    Read {
        /// The file.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// A config file named by `REEF_CONFIG` or `--config` does not exist.
    #[error(
        "the configuration file {} does not exist (named by {})",
        path.display(),
        if *source_layer == Source::Flag { "--config" } else { CONFIG_ENV }
    )]
    Missing {
        /// The file.
        path: PathBuf,
        /// [`Source::Env`] or [`Source::Flag`].
        source_layer: Source,
    },
    /// The config file is not valid TOML, or a value has the wrong type.
    #[error("parse the configuration file {}", path.display())]
    Parse {
        /// The file.
        path: PathBuf,
        /// toml's error, with the offending line and a caret under it.
        #[source]
        source: Box<toml::de::Error>,
    },
    /// The config file has a key no section defines.
    #[error("unknown key `{key}` in the configuration file {}", path.display())]
    UnknownKey {
        /// The file.
        path: PathBuf,
        /// The key as `section.key`, or the section alone when it has no
        /// keys.
        key: String,
        /// toml's error, with the offending line and a caret under it.
        #[source]
        source: Box<toml::de::Error>,
    },
    /// A path error [`reef_client::paths`] added after this daemon mapped
    /// its variants.
    #[error(transparent)]
    Paths(PathsError),
    /// A value parsed but breaks a rule, such as `lease.default` above
    /// `lease.max`.
    #[error("invalid {key} in the configuration file {}: {reason}", path.display())]
    Invalid {
        /// The file.
        path: PathBuf,
        /// The key as `section.key`.
        key: String,
        /// The rule it breaks.
        reason: String,
    },
}

impl Classify for ConfigError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::NoHome
            | Self::SocketPathTooLong { .. }
            | Self::Parse { .. }
            | Self::UnknownKey { .. }
            | Self::Invalid { .. } => ErrorKind::InvalidArgument,
            Self::Missing { .. } => ErrorKind::NotFound,
            Self::Paths(error) => error.kind(),
            Self::Io { source, .. } | Self::Read { source, .. } => {
                if source.kind() == io::ErrorKind::PermissionDenied {
                    ErrorKind::PermissionDenied
                } else {
                    ErrorKind::Io
                }
            }
        }
    }
}

impl From<PathsError> for ConfigError {
    fn from(error: PathsError) -> Self {
        match error {
            PathsError::NoHome => Self::NoHome,
            PathsError::SocketPathTooLong { path, max } => Self::SocketPathTooLong { path, max },
            PathsError::Io { path, source } => Self::Io { path, source },
            PathsError::Read { path, source } => Self::Read { path, source },
            PathsError::Missing { path, source_layer } => Self::Missing { path, source_layer },
            PathsError::Parse { path, source } => Self::Parse { path, source },
            // `PathsError` is non-exhaustive: a variant added later keeps its
            // own message and kind until it is given one here.
            other => Self::Paths(other),
        }
    }
}

/// The daemon's [`Paths`] from the settled ones, with the files the
/// client never needs.
fn paths_from(
    layered: Layered,
    daemon: &DaemonSection,
) -> Result<(Paths, Source, Source), ConfigError> {
    let settled = layered.finish(daemon.socket.as_deref(), daemon.pid_file.as_deref())?;
    let state_dir = settled.state_dir;
    let paths = Paths {
        config_file: settled.config_file,
        db: state_dir.join(DB_FILE),
        lock: state_dir.join(LOCK_FILE),
        pid: settled.pid,
        logs: state_dir.join("logs"),
        repos: state_dir.join("repos"),
        ui: state_dir.join("ui"),
        remote: state_dir.join("remote"),
        identity: state_dir.join("identity"),
        socket: settled.socket,
        state_dir,
    };
    Ok((paths, settled.socket_source, settled.pid_source))
}

impl Paths {
    /// Resolves every path from `overrides`, the environment, and the
    /// platform defaults, ignoring `config.toml` (see [`Config::load`] for
    /// the file's `[daemon]` section). Nothing is created.
    pub fn resolve(overrides: &PathOverrides) -> Result<Paths, ConfigError> {
        Self::resolve_with(overrides, |name| std::env::var_os(name), platform_defaults)
    }

    fn resolve_with(
        overrides: &PathOverrides,
        env: impl Fn(&str) -> Option<OsString>,
        defaults: impl FnOnce() -> Result<PlatformDefaults, PathsError>,
    ) -> Result<Paths, ConfigError> {
        let layered = Layered::resolve(overrides, env, defaults)?;
        Ok(paths_from(layered, &DaemonSection::default())?.0)
    }

    /// Paths under `state_dir` alone, ignoring the environment: the socket
    /// is `<state>/daemon.sock` and the config file `<state>/config.toml`.
    /// For tests and tools that run a daemon in a directory of their own.
    pub fn in_state_dir(state_dir: &Path) -> Result<Paths, ConfigError> {
        let overrides = PathOverrides {
            state_dir: Some(state_dir.to_owned()),
            ..PathOverrides::default()
        };
        Self::resolve_with(&overrides, |_| None, || Err(PathsError::NoHome))
    }

    /// The state directory of one repository, `<state>/repos/<repo-id>`.
    pub fn repo_dir(&self, id: RepoId) -> PathBuf {
        self.repos.join(id.to_string())
    }
}

impl Config {
    /// Whether the effective identity is the default's form, `reef
    /// <reef@host>`, which a sign-off, an author reset or a publish refuses
    /// (#258).
    pub fn identity_is_default(&self) -> bool {
        reef_lib::jj::push::is_default_identity(&self.identity.name, &self.identity.email)
    }

    /// Resolves the paths, reads and validates the config file, and computes
    /// the effective identity. Reads the environment; creates nothing.
    pub fn load(overrides: &PathOverrides) -> Result<Config, ConfigError> {
        Self::load_with(overrides, |name| std::env::var_os(name), platform_defaults)
    }

    fn load_with(
        overrides: &PathOverrides,
        env: impl Fn(&str) -> Option<OsString>,
        defaults: impl FnOnce() -> Result<PlatformDefaults, PathsError>,
    ) -> Result<Config, ConfigError> {
        let layered = Layered::resolve(overrides, env, defaults)?;
        let path = layered.config_file.clone();
        let home = layered.home.clone();
        let (mut file, file_keys, read) = match read_file(&path)? {
            Some((file, keys)) => (file, keys, true),
            // Only the implicit `<state>/config.toml` may be absent: a file
            // named by `REEF_CONFIG` or `--config` that is missing is a typo.
            None if layered.config_file_source != Source::Default => {
                return Err(ConfigError::Missing {
                    path,
                    source_layer: layered.config_file_source,
                });
            }
            None => (FileConfig::default(), BTreeSet::new(), false),
        };
        validate(&file, &path)?;
        // The default state directory's workspaces go under `~/.reef`
        // (#260): short and free of spaces. Another state directory keeps
        // them inside itself, as it keeps its socket.
        // A file that names that same root (`reef config show` saved as
        // `config.toml`) keeps it Reef's own.
        let workspace_base = home
            .map(|home| home.join(WORKSPACE_BASE_DIR))
            .and_then(|base| {
                let root = base.join(REPO_SHORT_PLACEHOLDER).to_str()?.to_owned();
                if !file_keys.contains("workspace.root") {
                    file.workspace.root = root;
                } else if file.workspace.root != root {
                    return None;
                }
                Some(base)
            });
        if layered.state_dir_source == Source::Default && !file_keys.contains("ui.listen") {
            file.ui.listen = format!("127.0.0.1:{DEFAULT_UI_PORT}");
        }
        let origin = Origin {
            state_dir: layered.state_dir_source,
            config_file: layered.config_file_source,
            config_file_read: read,
        };
        let (paths, socket_source, pid_source) = paths_from(layered, &file.daemon)?;
        let mut sources = default_sources();
        for key in file_keys {
            sources.insert(key, Source::File);
        }
        sources.insert("daemon.socket".to_owned(), socket_source);
        sources.insert("daemon.pid_file".to_owned(), pid_source);
        let mut config = Self::build(paths, file, sources, origin);
        config.workspace_base = workspace_base;
        Ok(config)
    }

    /// The default configuration for `paths`, reading no file and no
    /// environment. For tests and tools that run a daemon in a directory of
    /// their own ([`Paths::in_state_dir`]).
    pub fn with_defaults(paths: Paths) -> Config {
        let origin = Origin {
            state_dir: Source::Flag,
            config_file: Source::Default,
            config_file_read: false,
        };
        Self::build(paths, FileConfig::default(), default_sources(), origin)
    }

    fn build(
        paths: Paths,
        file: FileConfig,
        sources: BTreeMap<String, Source>,
        origin: Origin,
    ) -> Config {
        let operation = OperationIdentity {
            hostname: machine_hostname(),
            username: os_username(),
        };
        let identity = Identity {
            name: file.identity.name.clone(),
            email: file
                .identity
                .email
                .clone()
                .unwrap_or_else(|| format!("reef@{}", operation.hostname.to_lowercase())),
        };
        let log = LogOptions {
            file: Some(paths.logs.join(LOG_FILE_PREFIX)),
            keep_days: file.log.keep_days,
            ..LogOptions::default()
        };
        Config {
            paths,
            file,
            identity,
            operation,
            log,
            sources,
            origin,
            subscribe: crate::subscribe::Limits::default(),
            presence: crate::presence::Limits::default(),
            gc_timer: crate::maintenance::timer::Limits::default(),
            git_guard: None,
            web: crate::web::Limits::default(),
            remote_limits: crate::remote::Limits::default(),
            build_interval: Duration::from_secs(5),
            remote_flag: false,
            workspace_base: None,
        }
    }

    /// The directory holding `repo`'s workspaces: `workspace.root` with
    /// [`REPO_ID_PLACEHOLDER`] replaced by the id,
    /// [`REPO_SHORT_PLACEHOLDER`] by its first hex characters, a leading
    /// [`STATE_PLACEHOLDER`] by the state directory, and a relative result
    /// taken relative to the state directory.
    pub fn workspace_root(&self, repo: RepoId) -> PathBuf {
        let root = self
            .file
            .workspace
            .root
            .replace(REPO_ID_PLACEHOLDER, &repo.to_string())
            .replace(REPO_SHORT_PLACEHOLDER, &repo_short(repo));
        match root.strip_prefix(STATE_PLACEHOLDER) {
            Some(rest) => self.paths.state_dir.join(rest.trim_start_matches('/')),
            None => self.paths.state_dir.join(root),
        }
    }

    /// Every directory that may hold `repo`'s workspace directories:
    /// [`Config::workspace_root`], then, under the `~/.reef` default, the
    /// default from before #260, `<state>/repos/<repo-id>/ws`, where
    /// workspaces created before the upgrade stay until released. The start
    /// sweeps read both. A configured root is read alone, as before.
    pub fn workspace_roots(&self, repo: RepoId) -> Vec<PathBuf> {
        let root = self.workspace_root(repo);
        let legacy = self.paths.repo_dir(repo).join("ws");
        if self.workspace_base.is_none() || root == legacy {
            vec![root]
        } else {
            vec![root, legacy]
        }
    }

    /// Values that are allowed but probably wrong, one sentence each. The
    /// daemon logs them at start; loading runs before logging does.
    pub fn warnings(&self) -> Vec<String> {
        let lease = &self.file.lease;
        let mut warnings = Vec::new();
        if lease.heartbeat >= lease.default / 2 {
            warnings.push(format!(
                "lease.heartbeat ({}) is at least half of lease.default ({}); one missed heartbeat leaves a default lease little time before its grace",
                format_duration(lease.heartbeat),
                format_duration(lease.default)
            ));
        }
        warnings
    }

    /// `watcher.max_concurrent_scans`, defaulting to the number of CPUs.
    pub fn max_concurrent_scans(&self) -> usize {
        self.file
            .watcher
            .max_concurrent_scans
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, NonZeroUsize::get))
    }

    /// The jj settings every repository is opened and written with: the
    /// effective identity, `snapshot.max_new_file_size`, the operation host
    /// and user, and `gc.git_executable` as jj's `git.executable-path`.
    pub fn jj_settings(&self) -> Result<UserSettings, SettingsError> {
        self.jj_settings_for(Fsmonitor::None)
    }

    /// [`Config::jj_settings`] for working copies with `fsmonitor`: the
    /// daemon loads Watchman workspaces with [`Fsmonitor::Watchman`]
    /// (R1.14). That is [`SettingsError::FeatureDisabled`] in a build
    /// without the `watchman` feature.
    pub fn jj_settings_for(&self, fsmonitor: Fsmonitor) -> Result<UserSettings, SettingsError> {
        user_settings_from_spec(&SettingsSpec {
            identity: &self.identity,
            max_new_file_size: self.file.snapshot.max_new_file_size.0,
            operation_hostname: &self.operation.hostname,
            operation_username: &self.operation.username,
            fsmonitor,
            git_executable: &self.file.gc.git_executable,
        })
    }

    /// [`Config::file`] with every value computed at load filled in: the
    /// socket and pid file, the identity's email, and the scan limit. What
    /// `reef config show` prints.
    pub fn effective_file(&self) -> FileConfig {
        let mut file = self.file.clone();
        file.daemon.socket = Some(self.paths.socket.clone());
        file.daemon.pid_file = Some(self.paths.pid.clone());
        file.identity.email = Some(self.identity.email.clone());
        file.watcher.max_concurrent_scans = Some(self.max_concurrent_scans());
        file
    }

    /// The effective configuration as TOML that loads back to
    /// [`Config::effective_file`], each key followed by a
    /// `# source: default | file | env | flag` comment. Written by hand,
    /// since the `toml` serializer cannot emit comments.
    pub fn to_effective_toml(&self) -> String {
        let origin = |source: Source, extra: &str| format!("source: {source}{extra}");
        let mut out = String::new();
        let _ = writeln!(out, "# Effective configuration of the Reef daemon.");
        let _ = writeln!(
            out,
            "# state directory: {} ({})",
            self.paths.state_dir.display(),
            origin(self.origin.state_dir, "")
        );
        let _ = writeln!(
            out,
            "# config file: {} ({})",
            self.paths.config_file.display(),
            origin(
                self.origin.config_file,
                if self.origin.config_file_read {
                    ""
                } else {
                    "; not present, defaults apply"
                }
            )
        );
        for (section, entries) in self.effective_entries() {
            let _ = write!(out, "\n[{section}]\n");
            for (key, value) in entries {
                let source = self
                    .sources
                    .get(&format!("{section}.{key}"))
                    .copied()
                    .unwrap_or(Source::Default);
                let _ = writeln!(out, "{key} = {value}  # source: {source}");
            }
        }
        let source = self
            .sources
            .get("webhooks")
            .copied()
            .unwrap_or(Source::Default);
        for entry in &self.file.webhooks {
            let _ = write!(out, "\n[[webhooks]]\n");
            let values = [
                ("name", toml::Value::String(entry.name.clone()).to_string()),
                ("url", toml::Value::String(entry.url.clone()).to_string()),
                (
                    "secret_file",
                    toml::Value::String(entry.secret_file.to_string_lossy().into_owned())
                        .to_string(),
                ),
                (
                    "repos",
                    toml::Value::Array(
                        entry
                            .repos
                            .iter()
                            .cloned()
                            .map(toml::Value::String)
                            .collect(),
                    )
                    .to_string(),
                ),
                (
                    "harnesses",
                    toml::Value::Array(
                        entry
                            .harnesses
                            .iter()
                            .cloned()
                            .map(toml::Value::String)
                            .collect(),
                    )
                    .to_string(),
                ),
                ("quote", entry.quote.to_string()),
                (
                    "delay",
                    toml::Value::String(format_duration(entry.delay)).to_string(),
                ),
                ("allow_private", entry.allow_private.to_string()),
            ];
            for (key, value) in values {
                let _ = writeln!(out, "{key} = {value}  # source: {source}");
            }
        }
        out
    }

    /// Every key of [`Config::effective_file`] as TOML value text, by
    /// section, in [`KEYS`] order.
    #[expect(
        clippy::many_single_char_names,
        reason = "one-letter formatters keep the table one entry per line"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "one table entry per key, in KEYS order"
    )]
    fn effective_entries(&self) -> Vec<(&'static str, Vec<(&'static str, String)>)> {
        let f = self.effective_file();
        let s = |text: &str| toml::Value::String(text.to_owned()).to_string();
        let p =
            |path: &Option<PathBuf>| s(&path.as_deref().unwrap_or(Path::new("")).to_string_lossy());
        let d = |value: Duration| s(&format_duration(value));
        let n = |value: u64| value.to_string();
        let strings = |values: &[String]| {
            toml::Value::Array(values.iter().cloned().map(toml::Value::String).collect())
                .to_string()
        };
        let (l, w) = (&f.lease, &f.watcher);
        vec![
            (
                "daemon",
                vec![
                    ("socket", p(&f.daemon.socket)),
                    ("pid_file", p(&f.daemon.pid_file)),
                ],
            ),
            (
                "identity",
                vec![
                    ("name", s(&f.identity.name)),
                    ("email", s(f.identity.email.as_deref().unwrap_or_default())),
                ],
            ),
            ("log", vec![("keep_days", n(f.log.keep_days.into()))]),
            (
                "lease",
                vec![
                    ("default", d(l.default)),
                    ("max", d(l.max)),
                    ("grace", d(l.grace)),
                    ("restart_grace", d(l.restart_grace)),
                    ("heartbeat", d(l.heartbeat)),
                    ("tick", d(l.tick)),
                ],
            ),
            (
                "watcher",
                vec![
                    ("backend", s(w.backend.as_str())),
                    ("debounce", d(w.debounce)),
                    ("min_interval", d(w.min_interval)),
                    ("fallback_interval", d(w.fallback_interval)),
                    ("watched_fallback_interval", d(w.watched_fallback_interval)),
                    ("narrowed_max_paths", w.narrowed_max_paths.to_string()),
                    (
                        "max_concurrent_scans",
                        w.max_concurrent_scans.unwrap_or_default().to_string(),
                    ),
                    ("watchman_threshold_files", n(w.watchman_threshold_files)),
                    ("watchman_attach_quiet", d(w.watchman_attach_quiet)),
                    ("watchman_attach_defer_max", d(w.watchman_attach_defer_max)),
                    (
                        "notify_attach_background",
                        w.notify_attach_background.to_string(),
                    ),
                ],
            ),
            (
                "workspace",
                vec![
                    ("backend", s(&f.workspace.backend.to_string())),
                    ("root", s(&f.workspace.root)),
                    ("fuse_overlayfs", s(&f.workspace.fuse_overlayfs)),
                    ("overlay_nosuid", f.workspace.overlay_nosuid.to_string()),
                ],
            ),
            (
                "base_cache",
                vec![("max_entries", f.base_cache.max_entries.to_string())],
            ),
            (
                "gc",
                vec![
                    ("undo_window", d(f.gc.undo_window)),
                    ("interval", d(f.gc.interval)),
                    ("git_executable", s(&f.gc.git_executable)),
                    ("reindex_limit", n(f.gc.reindex_limit)),
                ],
            ),
            (
                "backup",
                vec![
                    ("retention", d(f.backup.retention)),
                    ("quiesce_max", d(f.backup.quiesce_max)),
                    (
                        "sqlite_pages_per_step",
                        n(f.backup.sqlite_pages_per_step.into()),
                    ),
                ],
            ),
            (
                "snapshot",
                vec![(
                    "max_new_file_size",
                    s(&f.snapshot.max_new_file_size.to_string()),
                )],
            ),
            (
                "repo",
                vec![
                    ("auto_register", f.repo.auto_register.to_string()),
                    (
                        "allow_foreign_owner",
                        f.repo.allow_foreign_owner.to_string(),
                    ),
                ],
            ),
            (
                "store",
                vec![("allow_builds", f.store.allow_builds.to_string())],
            ),
            (
                "disk",
                vec![
                    ("floor", s(&f.disk.floor.to_string())),
                    ("budget", s(&f.disk.budget.to_string())),
                    ("measure_interval", d(f.disk.measure_interval)),
                    (
                        "exclude_from_backups",
                        f.disk.exclude_from_backups.to_string(),
                    ),
                ],
            ),
            (
                "symbols",
                vec![
                    ("enabled", f.symbols.enabled.to_string()),
                    ("background", f.symbols.background.to_string()),
                    ("workers", f.symbols.workers.to_string()),
                    ("max_file_size", s(&f.symbols.max_file_size.to_string())),
                    ("max_size", s(&f.symbols.max_size.to_string())),
                ],
            ),
            (
                "history",
                vec![
                    ("enabled", f.history.enabled.to_string()),
                    ("retention", d(f.history.retention)),
                    ("max_size", s(&f.history.max_size.to_string())),
                    (
                        "backfill_operations",
                        f.history.backfill_operations.to_string(),
                    ),
                ],
            ),
            ("evidence", vec![("retention", d(f.evidence.retention))]),
            (
                "artifacts",
                vec![
                    ("retention", d(f.artifacts.retention)),
                    ("max_size", s(&f.artifacts.max_size.to_string())),
                    (
                        "max_object_size",
                        s(&f.artifacts.max_object_size.to_string()),
                    ),
                ],
            ),
            (
                "session_keys",
                vec![
                    ("lifetime", d(f.session_keys.lifetime)),
                    ("max_lifetime", d(f.session_keys.max_lifetime)),
                    ("default_identity", s(&f.session_keys.default_identity)),
                ],
            ),
            (
                "sigstore",
                vec![
                    ("enabled", f.sigstore.enabled.to_string()),
                    ("trusted_root", s(&f.sigstore.trusted_root)),
                ],
            ),
            (
                "provenance",
                vec![
                    ("enabled", f.provenance.enabled.to_string()),
                    ("compact_after", d(f.provenance.compact_after)),
                    ("retention", d(f.provenance.retention)),
                ],
            ),
            (
                "executor",
                vec![
                    ("default_wall_time", d(f.executor.default_wall_time)),
                    ("max_wall_time", d(f.executor.max_wall_time)),
                    ("queue_timeout", d(f.executor.queue_timeout)),
                    ("max_attempts", f.executor.max_attempts.to_string()),
                    ("max_open_jobs", f.executor.max_open_jobs.to_string()),
                    ("job_retention", d(f.executor.job_retention)),
                ],
            ),
            (
                "fetch",
                vec![
                    ("enabled", f.fetch.enabled.to_string()),
                    ("timeout", d(f.fetch.timeout)),
                ],
            ),
            (
                "git",
                vec![("memory_limit", s(&f.git.memory_limit.to_string()))],
            ),
            (
                "publish",
                vec![
                    ("enabled", f.publish.enabled.to_string()),
                    ("remotes", strings(&f.publish.remotes)),
                    ("branch_prefix", s(&f.publish.branch_prefix)),
                    ("timeout", d(f.publish.timeout)),
                    ("github_hosts", strings(&f.publish.github_hosts)),
                    ("gitlab_hosts", strings(&f.publish.gitlab_hosts)),
                    ("landings", f.publish.landings.to_string()),
                ],
            ),
            (
                "ui",
                vec![
                    ("enabled", f.ui.enabled.to_string()),
                    ("listen", s(&f.ui.listen)),
                ],
            ),
            (
                "remote",
                vec![
                    ("enabled", f.remote.enabled.to_string()),
                    ("listen", s(&f.remote.listen)),
                    (
                        "names",
                        toml::Value::Array(
                            f.remote
                                .names
                                .iter()
                                .map(|name| toml::Value::String(name.clone()))
                                .collect(),
                        )
                        .to_string(),
                    ),
                    ("tls_cert", s(&f.remote.tls_cert)),
                    ("tls_key", s(&f.remote.tls_key)),
                    ("origin", s(&f.remote.origin)),
                    ("push", f.remote.push.to_string()),
                ],
            ),
            (
                "status_index",
                vec![
                    ("enabled", f.status_index.enabled.to_string()),
                    ("sync_timeout", d(f.status_index.sync_timeout)),
                ],
            ),
            ("overlaps", vec![("max_age", d(f.overlaps.max_age))]),
            (
                "build",
                vec![
                    ("limit", f.build.limit.to_string()),
                    (
                        "jobs",
                        match f.build.jobs {
                            BuildJobs::Auto => s("auto"),
                            BuildJobs::Count(count) => count.to_string(),
                        },
                    ),
                    ("nice", f.build.nice.to_string()),
                    ("make_jobserver", f.build.make_jobserver.to_string()),
                    ("cargo_config", f.build.cargo_config.to_string()),
                ],
            ),
        ]
    }
}

fn default_sources() -> BTreeMap<String, Source> {
    KEYS.iter()
        .flat_map(|(section, keys)| keys.iter().map(move |key| format!("{section}.{key}")))
        .map(|key| (key, Source::Default))
        .collect()
}

/// The file at `path` and the `section.key`s it sets, or `None` when there
/// is no file.
fn read_file(path: &Path) -> Result<Option<(FileConfig, BTreeSet<String>)>, ConfigError> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_file(path, &text).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ConfigError::Read {
            path: path.to_owned(),
            source,
        }),
    }
}

fn parse_file(path: &Path, text: &str) -> Result<(FileConfig, BTreeSet<String>), ConfigError> {
    let table: toml::Table = text.parse().map_err(|source| ConfigError::Parse {
        path: path.to_owned(),
        source: Box::new(source),
    })?;
    check_byte_size(path, &table)?;
    let file: FileConfig = toml::from_str(text).map_err(|source: toml::de::Error| {
        let source = Box::new(source);
        // serde's message for `deny_unknown_fields`: "unknown field `x`, expected ...".
        match source
            .message()
            .strip_prefix("unknown field `")
            .and_then(|rest| rest.split('`').next())
        {
            Some(name) => ConfigError::UnknownKey {
                path: path.to_owned(),
                key: unknown_key(&table, name),
                source,
            },
            None => ConfigError::Parse {
                path: path.to_owned(),
                source,
            },
        }
    })?;
    let mut keys = BTreeSet::new();
    for (section, value) in &table {
        if let Some(entries) = value.as_table() {
            for key in entries.keys() {
                keys.insert(format!("{section}.{key}"));
            }
        } else if value.is_array() {
            keys.insert(section.clone());
        }
    }
    Ok((file, keys))
}

/// The full `section.key` of the unknown `name` toml reported: a key in a
/// known section, or an unknown section with its first key.
fn unknown_key(table: &toml::Table, name: &str) -> String {
    let known = |section: &str| KEYS.iter().find(|(s, _)| *s == section).map(|(_, k)| *k);
    if let Some(value) = table.get(name).filter(|_| known(name).is_none()) {
        return match value.as_table().and_then(|t| t.keys().next()) {
            Some(first) => format!("{name}.{first}"),
            None => name.to_owned(),
        };
    }
    for (section, value) in table {
        let Some(keys) = known(section) else {
            continue;
        };
        if keys.contains(&name) {
            continue;
        }
        match value {
            toml::Value::Table(entries) if entries.contains_key(name) => {
                return format!("{section}.{name}");
            }
            toml::Value::Array(entries) => {
                for (index, entry) in entries.iter().enumerate() {
                    if entry
                        .as_table()
                        .is_some_and(|entries| entries.contains_key(name))
                    {
                        return format!("{section}[{index}].{name}");
                    }
                }
            }
            _ => {}
        }
    }
    name.to_owned()
}

/// `snapshot.max_new_file_size` must parse as a size; checked before serde so
/// a bad size is [`ConfigError::Invalid`] naming the key.
fn check_byte_size(path: &Path, table: &toml::Table) -> Result<(), ConfigError> {
    let value = table
        .get("snapshot")
        .and_then(toml::Value::as_table)
        .and_then(|snapshot| snapshot.get("max_new_file_size"));
    let reason = match value {
        Some(toml::Value::String(text)) => parse_byte_size(text).err().map(|e| e.to_string()),
        Some(toml::Value::Integer(bytes)) if *bytes < 0 => {
            Some("a size cannot be negative".to_owned())
        }
        _ => None,
    };
    match reason {
        Some(reason) => Err(ConfigError::Invalid {
            path: path.to_owned(),
            key: "snapshot.max_new_file_size".to_owned(),
            reason,
        }),
        None => Ok(()),
    }
}

/// The `[lease]` rules of [`validate`], in order: each holds, or names its
/// key and why not.
fn lease_rules(lease: &LeaseSection) -> [(bool, &'static str, String); 8] {
    let fd = |value: Duration| format_duration(value);
    [
        (
            lease.default <= lease.max,
            "lease.default",
            format!(
                "{} is longer than lease.max ({})",
                fd(lease.default),
                fd(lease.max)
            ),
        ),
        (
            lease.grace <= lease.default,
            "lease.grace",
            format!(
                "{} is longer than lease.default ({})",
                fd(lease.grace),
                fd(lease.default)
            ),
        ),
        (
            lease.restart_grace <= lease.max,
            "lease.restart_grace",
            format!(
                "{} is longer than lease.max ({})",
                fd(lease.restart_grace),
                fd(lease.max)
            ),
        ),
        (
            !lease.tick.is_zero(),
            "lease.tick",
            "must be above zero".to_owned(),
        ),
        (
            lease.restart_grace >= lease.tick,
            "lease.restart_grace",
            format!(
                "{} must be at least lease.tick ({}), or a restart could reclaim on its first tick",
                fd(lease.restart_grace),
                fd(lease.tick)
            ),
        ),
        (
            lease.tick < lease.grace,
            "lease.tick",
            format!(
                "{} must be shorter than lease.grace ({})",
                fd(lease.tick),
                fd(lease.grace)
            ),
        ),
        (
            !lease.heartbeat.is_zero(),
            "lease.heartbeat",
            "must be above zero".to_owned(),
        ),
        (
            lease.heartbeat < lease.default,
            "lease.heartbeat",
            format!(
                "{} must be shorter than lease.default ({})",
                fd(lease.heartbeat),
                fd(lease.default)
            ),
        ),
    ]
}

/// Whether `retention` is `0s` or from 1 day to 10 years (R3.02).
fn retention_ok(retention: Duration) -> bool {
    retention.is_zero()
        || (Duration::from_hours(24)..=Duration::from_hours(10 * 365 * 24)).contains(&retention)
}

/// Whether `name` is a webhook entry's name: `[a-z0-9][a-z0-9-]{0,31}`.
fn webhook_name_ok(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    name.len() <= 32
        && (first.is_ascii_lowercase() || first.is_ascii_digit())
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// The `[[webhooks]]` rules of [`validate`]: each entry holds, or names its
/// key and why not.
fn validate_webhooks(webhooks: &[WebhookEntry], path: &Path) -> Result<(), ConfigError> {
    let invalid = |key: String, reason: String| ConfigError::Invalid {
        path: path.to_owned(),
        key,
        reason,
    };
    if webhooks.len() > crate::webhooks::MAX_ENDPOINTS {
        return Err(invalid(
            "webhooks".to_owned(),
            format!("at most {} entries", crate::webhooks::MAX_ENDPOINTS),
        ));
    }
    let mut names = BTreeSet::new();
    for (index, entry) in webhooks.iter().enumerate() {
        let key = |name: &str| format!("webhooks[{index}].{name}");
        if !webhook_name_ok(&entry.name) {
            return Err(invalid(
                key("name"),
                format!("{:?} must match [a-z0-9][a-z0-9-]{{0,31}}", entry.name),
            ));
        }
        if !names.insert(entry.name.as_str()) {
            return Err(invalid(key("name"), "must be unique".to_owned()));
        }
        if let Err(refused) = crate::outbound::check_webhook_url(&entry.url) {
            return Err(invalid(
                key("url"),
                format!("the URL was refused ({})", refused.check()),
            ));
        }
        if !entry.secret_file.is_absolute() {
            return Err(invalid(
                key("secret_file"),
                format!("{} must be an absolute path", entry.secret_file.display()),
            ));
        }
        if entry.delay > crate::webhooks::MAX_DELAY {
            return Err(invalid(
                key("delay"),
                format!(
                    "must be at most {}",
                    format_duration(crate::webhooks::MAX_DELAY)
                ),
            ));
        }
        if entry.repos.iter().any(String::is_empty) {
            return Err(invalid(
                key("repos"),
                "must not contain an empty string".to_owned(),
            ));
        }
        if entry.harnesses.iter().any(String::is_empty) {
            return Err(invalid(
                key("harnesses"),
                "must not contain an empty string".to_owned(),
            ));
        }
        if let Some(long) = entry
            .harnesses
            .iter()
            .find(|harness| harness.len() > MAX_HARNESS_BYTES)
        {
            return Err(invalid(
                key("harnesses"),
                format!("{long:?} is over {MAX_HARNESS_BYTES} bytes"),
            ));
        }
    }
    Ok(())
}

/// The rules values must keep beyond their types.
#[expect(clippy::too_many_lines, reason = "one row per bound")]
fn validate(file: &FileConfig, path: &Path) -> Result<(), ConfigError> {
    let fd = |value: Duration| format_duration(value);
    let (lease, watcher) = (&file.lease, &file.watcher);
    let root = &file.workspace.root;
    let path_empty = |path: Option<&PathBuf>| path.is_some_and(|p| p.as_os_str().is_empty());
    let required = [
        (path_empty(file.daemon.socket.as_ref()), "daemon.socket"),
        (path_empty(file.daemon.pid_file.as_ref()), "daemon.pid_file"),
        (file.identity.name.is_empty(), "identity.name"),
        (
            file.identity.email.as_ref().is_some_and(String::is_empty),
            "identity.email",
        ),
        (
            file.workspace.fuse_overlayfs.is_empty(),
            "workspace.fuse_overlayfs",
        ),
        (file.gc.git_executable.is_empty(), "gc.git_executable"),
    ];
    if let Some((_, key)) = required.into_iter().find(|(empty, _)| *empty) {
        return Err(ConfigError::Invalid {
            path: path.to_owned(),
            key: key.to_owned(),
            reason: "must not be empty".to_owned(),
        });
    }
    validate_webhooks(&file.webhooks, path)?;
    let rules = lease_rules(lease).into_iter().chain([
        (
            file.git.memory_limit.0 >= 64 << 20,
            "git.memory_limit",
            "must be at least 64MiB".to_owned(),
        ),
        (
            watcher.debounce < watcher.fallback_interval,
            "watcher.debounce",
            format!(
                "{} must be shorter than watcher.fallback_interval ({})",
                fd(watcher.debounce),
                fd(watcher.fallback_interval)
            ),
        ),
        (
            watcher.max_concurrent_scans != Some(0),
            "watcher.max_concurrent_scans",
            "must be at least 1".to_owned(),
        ),
        (
            file.base_cache.max_entries >= 1,
            "base_cache.max_entries",
            "must be at least 1".to_owned(),
        ),
        (
            file.gc.interval.is_zero() || file.gc.interval >= Duration::from_hours(1),
            "gc.interval",
            "must be 0s (off) or at least 1h".to_owned(),
        ),
        (
            (Duration::from_mins(1)..=Duration::from_hours(24))
                .contains(&file.disk.measure_interval),
            "disk.measure_interval",
            "must be from 1m to 24h".to_owned(),
        ),
        (
            file.log.keep_days >= 1,
            "log.keep_days",
            "must be at least 1".to_owned(),
        ),
        (
            (1 << 10..=16 << 20).contains(&file.symbols.max_file_size.0),
            "symbols.max_file_size",
            "must be from 1KiB to 16MiB".to_owned(),
        ),
        (
            file.symbols.max_size.0 >= 64 << 20,
            "symbols.max_size",
            "must be at least 64MiB".to_owned(),
        ),
        (
            file.symbols.workers <= 64,
            "symbols.workers",
            "must be at most 64".to_owned(),
        ),
        (
            (Duration::from_hours(24)..=Duration::from_hours(10 * 365 * 24))
                .contains(&file.history.retention),
            "history.retention",
            "must be from 1d to 10 years".to_owned(),
        ),
        (
            file.history.max_size.0 >= 16 << 20,
            "history.max_size",
            "must be at least 16MiB".to_owned(),
        ),
        (
            retention_ok(file.evidence.retention),
            "evidence.retention",
            "must be 0s (keep all) or from 1d to 10 years".to_owned(),
        ),
        (
            retention_ok(file.artifacts.retention),
            "artifacts.retention",
            "must be 0s (never by age) or from 1d to 10 years".to_owned(),
        ),
        (
            file.artifacts.max_size.0 >= 64 << 20,
            "artifacts.max_size",
            "must be at least 64MiB".to_owned(),
        ),
        (
            (1 << 10..=64 << 30).contains(&file.artifacts.max_object_size.0),
            "artifacts.max_object_size",
            "must be from 1KiB to 64GiB".to_owned(),
        ),
        (
            (Duration::from_mins(5)..=Duration::from_hours(7 * 24))
                .contains(&file.session_keys.max_lifetime),
            "session_keys.max_lifetime",
            "must be from 5m to 7d".to_owned(),
        ),
        (
            (Duration::from_mins(5)..=file.session_keys.max_lifetime)
                .contains(&file.session_keys.lifetime),
            "session_keys.lifetime",
            format!(
                "must be from 5m to session_keys.max_lifetime ({})",
                fd(file.session_keys.max_lifetime)
            ),
        ),
        (
            retention_ok(file.provenance.compact_after),
            "provenance.compact_after",
            "must be 0s (never compact) or from 1d to 10 years".to_owned(),
        ),
        (
            retention_ok(file.provenance.retention),
            "provenance.retention",
            "must be 0s (keep all) or from 1d to 10 years".to_owned(),
        ),
        (
            (Duration::from_mins(1)..=Duration::from_hours(7 * 24))
                .contains(&file.executor.max_wall_time),
            "executor.max_wall_time",
            "must be from 1m to 7d".to_owned(),
        ),
        (
            (Duration::from_secs(1)..=file.executor.max_wall_time)
                .contains(&file.executor.default_wall_time),
            "executor.default_wall_time",
            format!(
                "must be from 1s to executor.max_wall_time ({})",
                fd(file.executor.max_wall_time)
            ),
        ),
        (
            (Duration::from_mins(1)..=Duration::from_hours(7 * 24))
                .contains(&file.executor.queue_timeout),
            "executor.queue_timeout",
            "must be from 1m to 7d".to_owned(),
        ),
        (
            (1..=10).contains(&file.executor.max_attempts),
            "executor.max_attempts",
            "must be from 1 to 10".to_owned(),
        ),
        (
            (1..=100_000).contains(&file.executor.max_open_jobs),
            "executor.max_open_jobs",
            "must be from 1 to 100000".to_owned(),
        ),
        (
            retention_ok(file.executor.job_retention),
            "executor.job_retention",
            "must be 0s (keep all) or from 1d to 10 years".to_owned(),
        ),
        (
            file.session_keys.default_identity.is_empty()
                || reef_evidence::session::is_name(&file.session_keys.default_identity),
            "session_keys.default_identity",
            "must be empty or an identity name, [a-z0-9][a-z0-9._-]{0,62}".to_owned(),
        ),
        (
            file.ui.listen_port().is_ok(),
            "ui.listen",
            file.ui.listen_port().err().unwrap_or_default(),
        ),
        (
            (Duration::from_millis(10)..=Duration::from_mins(1))
                .contains(&file.status_index.sync_timeout),
            "status_index.sync_timeout",
            "must be from 10ms to 60s".to_owned(),
        ),
        (
            file.build.nice <= 19,
            "build.nice",
            "must be from 0 to 19".to_owned(),
        ),
        (
            file.backup.sqlite_pages_per_step >= 1,
            "backup.sqlite_pages_per_step",
            "must be at least 1".to_owned(),
        ),
        (
            (root.contains(REPO_ID_PLACEHOLDER) || root.contains(REPO_SHORT_PLACEHOLDER))
                && root.rfind(STATE_PLACEHOLDER).is_none_or(|at| at == 0),
            "workspace.root",
            format!(
                "{root:?} must contain {REPO_ID_PLACEHOLDER} or {REPO_SHORT_PLACEHOLDER}, and {STATE_PLACEHOLDER} only at the start"
            ),
        ),
    ]);
    if !file.sigstore.trusted_root.is_empty()
        && !Path::new(&file.sigstore.trusted_root).is_absolute()
    {
        return Err(ConfigError::Invalid {
            path: path.to_owned(),
            key: "sigstore.trusted_root".to_owned(),
            reason: format!("{:?} must be an absolute path", file.sigstore.trusted_root),
        });
    }
    if let Some((key, reason)) = file.fetch.invalid() {
        return Err(ConfigError::Invalid {
            path: path.to_owned(),
            key: key.to_owned(),
            reason,
        });
    }
    if let Some((key, reason)) = file.publish.invalid() {
        return Err(ConfigError::Invalid {
            path: path.to_owned(),
            key: key.to_owned(),
            reason,
        });
    }
    if let Some((key, reason)) = file.remote.invalid() {
        return Err(ConfigError::Invalid {
            path: path.to_owned(),
            key: key.to_owned(),
            reason,
        });
    }
    match rules.into_iter().find(|(ok, _, _)| !ok) {
        Some((_, key, reason)) => Err(ConfigError::Invalid {
            path: path.to_owned(),
            key: key.to_owned(),
            reason,
        }),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests;
