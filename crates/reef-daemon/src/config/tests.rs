use std::collections::HashMap;

use tempfile::TempDir;

use super::*;

fn resolve(
    overrides: &PathOverrides,
    vars: &[(&str, &str)],
    runtime_dir: Option<&str>,
) -> Result<Paths, ConfigError> {
    let vars: HashMap<_, _> = vars.iter().copied().collect();
    Paths::resolve_with(
        overrides,
        |name| vars.get(name).map(OsString::from),
        || {
            Ok(PlatformDefaults {
                state_dir: PathBuf::from("/home/u/.local/state/reef"),
                runtime_dir: runtime_dir.map(PathBuf::from),
                home: Some(PathBuf::from("/home/u")),
            })
        },
    )
}

/// A state directory in a temporary directory, with `config.toml` holding
/// `file` when given.
fn state_dir(file: Option<&str>) -> TempDir {
    let tmp = tempfile::Builder::new().prefix("reef-").tempdir().unwrap();
    if let Some(text) = file {
        std::fs::write(tmp.path().join("config.toml"), text).unwrap();
    }
    tmp
}

/// [`Config::load_with`] with the state directory `tmp` given through
/// `REEF_STATE_DIR`, plus `vars`.
fn load(
    tmp: &TempDir,
    overrides: &PathOverrides,
    vars: &[(&str, &str)],
) -> Result<Config, ConfigError> {
    let mut vars: HashMap<String, OsString> = vars
        .iter()
        .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
        .collect();
    vars.insert(STATE_DIR_ENV.to_owned(), tmp.path().as_os_str().to_owned());
    Config::load_with(
        overrides,
        |name| vars.get(name).cloned(),
        || Err(PathsError::NoHome),
    )
}

fn load_file(text: &str) -> Result<Config, ConfigError> {
    load(&state_dir(Some(text)), &PathOverrides::default(), &[])
}

#[test]
fn defaults_and_layout() {
    let paths = resolve(&PathOverrides::default(), &[], None).unwrap();
    let state = Path::new("/home/u/.local/state/reef");
    assert_eq!(paths.state_dir, state);
    assert_eq!(paths.socket, state.join("daemon.sock"));
    assert_eq!(paths.config_file, state.join("config.toml"));
    assert_eq!(paths.db, state.join("reef.sqlite3"));
    assert_eq!(paths.lock, state.join("daemon.lock"));
    assert_eq!(paths.pid, state.join("daemon.pid"));
    assert_eq!(paths.logs, state.join("logs"));
    let id = RepoId::generate();
    assert_eq!(paths.repo_dir(id), state.join("repos").join(id.to_string()));
}

#[test]
fn runtime_dir_only_for_the_default_state_dir() {
    let paths = resolve(&PathOverrides::default(), &[], Some("/run/user/1")).unwrap();
    assert_eq!(paths.socket, Path::new("/run/user/1/reef/daemon.sock"));
    let paths = resolve(
        &PathOverrides::default(),
        &[(STATE_DIR_ENV, "/tmp/s")],
        Some("/run/user/1"),
    )
    .unwrap();
    assert_eq!(paths.socket, Path::new("/tmp/s/daemon.sock"));
}

#[test]
fn overrides_win_over_env() {
    let overrides = PathOverrides {
        state_dir: Some("/a".into()),
        socket: None,
        config_file: Some("/c.toml".into()),
    };
    let paths = resolve(
        &overrides,
        &[
            (STATE_DIR_ENV, "/b"),
            (SOCKET_ENV, "/s.sock"),
            (CONFIG_ENV, "/d.toml"),
        ],
        None,
    )
    .unwrap();
    assert_eq!(paths.state_dir, Path::new("/a"));
    assert_eq!(paths.socket, Path::new("/s.sock"));
    assert_eq!(paths.config_file, Path::new("/c.toml"));
}

#[test]
fn empty_env_is_unset_and_relative_is_absolutized() {
    let paths = resolve(&PathOverrides::default(), &[(STATE_DIR_ENV, "")], None).unwrap();
    assert_eq!(paths.state_dir, Path::new("/home/u/.local/state/reef"));
    let paths = resolve(&PathOverrides::default(), &[(STATE_DIR_ENV, "rel")], None).unwrap();
    assert!(paths.state_dir.is_absolute());
    assert!(paths.state_dir.ends_with("rel"));
}

#[test]
fn socket_length_limit() {
    let ok = format!("/{}", "s".repeat(SOCKET_PATH_MAX - 1));
    assert!(resolve(&PathOverrides::default(), &[(SOCKET_ENV, &ok)], None).is_ok());
    let long = format!("/{}", "s".repeat(SOCKET_PATH_MAX));
    let err = resolve(&PathOverrides::default(), &[(SOCKET_ENV, &long)], None).unwrap_err();
    assert!(
        matches!(err, ConfigError::SocketPathTooLong { max: SOCKET_PATH_MAX, ref path } if path.as_os_str().len() == SOCKET_PATH_MAX + 1)
    );
    assert_eq!(err.kind(), ErrorKind::InvalidArgument);
}

#[test]
fn in_state_dir_ignores_the_environment() {
    let paths = Paths::in_state_dir(Path::new("/tmp/reef-x")).unwrap();
    assert_eq!(paths.socket, Path::new("/tmp/reef-x/daemon.sock"));
}

/// Test 1: every default is the README's.
#[test]
fn defaults_load_with_no_file() {
    let tmp = state_dir(None);
    let config = load(&tmp, &PathOverrides::default(), &[]).unwrap();
    let state = tmp.path();
    let f = &config.file;
    let mins = Duration::from_mins;
    let days = |n: u64| Duration::from_hours(n * 24);

    assert_eq!(config.paths.socket, state.join("daemon.sock"));
    assert_eq!(config.paths.pid, state.join("daemon.pid"));
    assert_eq!(f.daemon, DaemonSection::default());
    assert_eq!(f.identity.name, "reef");
    assert_eq!(f.identity.email, None);
    assert_eq!(config.identity.name, "reef");
    assert_eq!(
        config.identity.email,
        format!("reef@{}", machine_hostname().to_lowercase())
    );
    assert_eq!(f.log.keep_days, 7);
    assert_eq!(config.log.keep_days, 7);
    assert_eq!(f.lease.default, mins(30));
    assert_eq!(f.lease.max, Duration::from_hours(24));
    assert_eq!(f.lease.grace, mins(5));
    assert_eq!(f.lease.restart_grace, mins(5));
    assert_eq!(f.lease.heartbeat, Duration::from_secs(60));
    assert_eq!(f.lease.tick, Duration::from_secs(10));
    assert_eq!(f.watcher.backend, WatcherBackend::Auto);
    assert_eq!(f.watcher.debounce, Duration::from_millis(500));
    assert_eq!(f.watcher.min_interval, Duration::from_secs(1));
    assert_eq!(f.watcher.fallback_interval, Duration::from_secs(60));
    assert_eq!(f.watcher.watched_fallback_interval, Duration::from_mins(10));
    assert_eq!(f.watcher.narrowed_max_paths, 1000);
    assert_eq!(f.watcher.max_concurrent_scans, None);
    assert_eq!(
        config.max_concurrent_scans(),
        std::thread::available_parallelism().unwrap().get()
    );
    assert_eq!(f.watcher.watchman_threshold_files, 50_000);
    assert_eq!(f.watcher.watchman_attach_quiet, Duration::from_secs(2));
    assert_eq!(f.watcher.watchman_attach_defer_max, Duration::from_secs(10));
    assert!(f.watcher.notify_attach_background);
    assert_eq!(f.workspace.backend, BackendChoice::Auto);
    assert_eq!(f.workspace.root, "<state>/repos/<repo-id>/ws");
    assert_eq!(f.workspace.fuse_overlayfs, "fuse-overlayfs");
    assert!(!f.workspace.overlay_nosuid);
    assert_eq!(f.base_cache.max_entries, 8);
    assert_eq!(f.gc.undo_window, days(7));
    assert_eq!(f.gc.interval, days(1));
    assert_eq!(f.gc.git_executable, "git");
    assert_eq!(f.gc.reindex_limit, 100_000);
    assert_eq!(f.backup.retention, days(30));
    assert_eq!(f.backup.quiesce_max, Duration::from_secs(60));
    assert_eq!(f.backup.sqlite_pages_per_step, 256);
    assert_eq!(f.snapshot.max_new_file_size, ByteSize(1 << 20));

    assert!(config.sources.values().all(|s| *s == Source::Default));
    assert_eq!(
        config.sources.len(),
        KEYS.iter().map(|(_, keys)| keys.len()).sum::<usize>()
    );
    assert_eq!(config.origin.state_dir, Source::Env);
    assert!(!config.origin.config_file_read);
    assert!(
        std::fs::read_dir(state).unwrap().next().is_none(),
        "loading creates nothing"
    );
}

/// Test 2.
#[test]
fn file_wins_over_default() {
    let config = load_file("[lease]\ndefault = \"2h\"\n").unwrap();
    assert_eq!(config.file.lease.default, Duration::from_hours(2));
    assert_eq!(config.sources["lease.default"], Source::File);
    assert_eq!(config.sources["lease.max"], Source::Default);
    assert!(config.origin.config_file_read);
}

/// Test 3, and the rest of the socket's layers.
#[test]
fn env_socket_wins_over_file() {
    let tmp = state_dir(Some("[daemon]\nsocket = \"/tmp/file.sock\"\n"));
    let none = PathOverrides::default();
    let config = load(&tmp, &none, &[(SOCKET_ENV, "/tmp/env.sock")]).unwrap();
    assert_eq!(config.paths.socket, Path::new("/tmp/env.sock"));
    assert_eq!(config.sources["daemon.socket"], Source::Env);

    let config = load(&tmp, &none, &[]).unwrap();
    assert_eq!(config.paths.socket, Path::new("/tmp/file.sock"));
    assert_eq!(config.sources["daemon.socket"], Source::File);

    let flag = PathOverrides {
        socket: Some("/tmp/flag.sock".into()),
        ..PathOverrides::default()
    };
    let config = load(&tmp, &flag, &[(SOCKET_ENV, "/tmp/env.sock")]).unwrap();
    assert_eq!(config.paths.socket, Path::new("/tmp/flag.sock"));
    assert_eq!(config.sources["daemon.socket"], Source::Flag);
}

#[test]
fn relative_paths_in_the_file_are_under_the_state_dir() {
    let tmp = state_dir(Some(
        "[daemon]\nsocket = \"s.sock\"\npid_file = \"run/p.pid\"\n",
    ));
    let config = load(&tmp, &PathOverrides::default(), &[]).unwrap();
    assert_eq!(config.paths.socket, tmp.path().join("s.sock"));
    assert_eq!(config.paths.pid, tmp.path().join("run/p.pid"));
    assert_eq!(config.sources["daemon.pid_file"], Source::File);
}

#[test]
fn a_named_config_file_must_exist() {
    let tmp = state_dir(None);
    let missing = tmp.path().join("confg.toml");
    let err = load(
        &tmp,
        &PathOverrides::default(),
        &[(CONFIG_ENV, missing.to_str().unwrap())],
    )
    .unwrap_err();
    assert!(
        matches!(&err, ConfigError::Missing { path, source_layer: Source::Env } if *path == missing),
        "{err:?}"
    );
    assert_eq!(err.kind(), ErrorKind::NotFound);
    assert!(err.to_string().contains(CONFIG_ENV), "{err}");
    let flag = PathOverrides {
        config_file: Some(missing.clone()),
        ..PathOverrides::default()
    };
    let err = load(&tmp, &flag, &[]).unwrap_err();
    assert!(err.to_string().contains("--config"), "{err}");
}

#[test]
fn reef_config_names_the_file() {
    let tmp = state_dir(None);
    let other = tmp.path().join("other.toml");
    std::fs::write(&other, "[base_cache]\nmax_entries = 3\n").unwrap();
    let config = load(
        &tmp,
        &PathOverrides::default(),
        &[(CONFIG_ENV, other.to_str().unwrap())],
    )
    .unwrap();
    assert_eq!(config.paths.config_file, other);
    assert_eq!(config.origin.config_file, Source::Env);
    assert_eq!(config.file.base_cache.max_entries, 3);
}

/// Test 4.
#[test]
fn unknown_key_names_the_key_and_the_file() {
    for (text, expected) in [
        ("[leas]\ndefault = \"2h\"\n", "leas.default"),
        ("leas.default = \"2h\"\n", "leas.default"),
        ("[lease]\ndefualt = \"2h\"\n", "lease.defualt"),
    ] {
        let err = load_file(text).unwrap_err();
        let ConfigError::UnknownKey { key, path, .. } = &err else {
            panic!("{text:?}: {err:?}");
        };
        assert_eq!(key, expected);
        assert!(path.ends_with("config.toml"));
        assert_eq!(err.kind(), ErrorKind::InvalidArgument);
        let message = reef_lib::error::ErrorChain(&err).to_string();
        assert!(message.contains(expected), "{message}");
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(message.contains("line "), "toml's span is kept: {message}");
    }
}

#[test]
fn syntax_and_type_errors_are_parse_errors() {
    for text in [
        "[lease\n",
        "[lease]\ndefault = 5\n",
        "[lease]\ndefault = \"2 fortnights\"\n",
        "[base_cache]\nmax_entries = \"many\"\n",
        "[workspace]\nbackend = \"zfs\"\n",
        "[watcher]\nbackend = \"inotify\"\n",
    ] {
        let err = load_file(text).unwrap_err();
        assert!(
            matches!(err, ConfigError::Parse { .. }),
            "{text:?}: {err:?}"
        );
        assert_eq!(err.kind(), ErrorKind::InvalidArgument);
    }
}

/// Test 5, and every other rule.
#[test]
fn validation_names_the_key() {
    for (text, expected) in [
        (
            "[lease]\ndefault = \"2d\"\nmax = \"24h\"\n",
            "lease.default",
        ),
        ("[lease]\ntick = \"5m\"\n", "lease.tick"),
        ("[lease]\ntick = \"0s\"\n", "lease.tick"),
        ("[lease]\nheartbeat = \"0s\"\n", "lease.heartbeat"),
        ("[lease]\ndefault = \"1m\"\n", "lease.grace"),
        ("[lease]\nrestart_grace = \"0s\"\n", "lease.restart_grace"),
        (
            "[lease]\nmax = \"1h\"\ndefault = \"1h\"\nrestart_grace = \"2h\"\n",
            "lease.restart_grace",
        ),
        (
            "[lease]\ndefault = \"10m\"\nheartbeat = \"10m\"\n",
            "lease.heartbeat",
        ),
        ("[watcher]\ndebounce = \"2m\"\n", "watcher.debounce"),
        (
            "[watcher]\nmax_concurrent_scans = 0\n",
            "watcher.max_concurrent_scans",
        ),
        ("[base_cache]\nmax_entries = 0\n", "base_cache.max_entries"),
        ("[log]\nkeep_days = 0\n", "log.keep_days"),
        (
            "[backup]\nsqlite_pages_per_step = 0\n",
            "backup.sqlite_pages_per_step",
        ),
        (
            "[snapshot]\nmax_new_file_size = \"1MB\"\n",
            "snapshot.max_new_file_size",
        ),
        (
            "[snapshot]\nmax_new_file_size = -1\n",
            "snapshot.max_new_file_size",
        ),
        ("[workspace]\nroot = \"/ws\"\n", "workspace.root"),
        ("[daemon]\nsocket = \"\"\n", "daemon.socket"),
        ("[daemon]\npid_file = \"\"\n", "daemon.pid_file"),
        ("[identity]\nname = \"\"\n", "identity.name"),
        ("[identity]\nemail = \"\"\n", "identity.email"),
        (
            "[workspace]\nfuse_overlayfs = \"\"\n",
            "workspace.fuse_overlayfs",
        ),
        ("[gc]\ngit_executable = \"\"\n", "gc.git_executable"),
        ("[gc]\ninterval = \"30m\"\n", "gc.interval"),
        (
            "[workspace]\nroot = \"/x/<state>/<repo-id>\"\n",
            "workspace.root",
        ),
        (
            "[workspace]\nroot = \"/x/<state>/<repo-short>\"\n",
            "workspace.root",
        ),
    ] {
        let err = load_file(text).unwrap_err();
        let ConfigError::Invalid { key, .. } = &err else {
            panic!("{text:?}: {err:?}");
        };
        assert_eq!(key, expected, "{text:?}");
        assert_eq!(err.kind(), ErrorKind::InvalidArgument);
    }
}

#[test]
fn gc_interval_is_off_or_at_least_an_hour() {
    assert_eq!(
        load_file("[gc]\ninterval = \"0s\"\n")
            .unwrap()
            .file
            .gc
            .interval,
        Duration::ZERO
    );
    assert_eq!(
        load_file("[gc]\ninterval = \"1h\"\n")
            .unwrap()
            .file
            .gc
            .interval,
        Duration::from_hours(1)
    );
    let err = load_file("[gc]\ninterval = \"30m\"\n").unwrap_err();
    let ConfigError::Invalid { key, reason, .. } = &err else {
        panic!("{err:?}");
    };
    assert_eq!(key, "gc.interval");
    assert_eq!(reason, "must be 0s (off) or at least 1h");
}

// R3.02 test 16: `[evidence]` and `[artifacts]` parse, print, keep their
// defaults, and refuse values out of range.
#[test]
fn evidence_and_artifact_keys() {
    let days = |n: u64| Duration::from_hours(n * 24);
    let defaults = load_file("").unwrap().file;
    assert_eq!(defaults.evidence.retention, days(90));
    assert_eq!(defaults.artifacts.retention, days(30));
    assert_eq!(defaults.artifacts.max_size, ByteSize(10 << 30));
    assert_eq!(defaults.artifacts.max_object_size, ByteSize(1 << 30));
    let set = load_file(
        "[evidence]\nretention = \"0s\"\n[artifacts]\nretention = \"7d\"\nmax_size = \"64MiB\"\nmax_object_size = \"64GiB\"\n",
    )
    .unwrap();
    assert_eq!(set.file.evidence.retention, Duration::ZERO);
    assert_eq!(set.file.artifacts.retention, days(7));
    assert_eq!(set.file.artifacts.max_size, ByteSize(64 << 20));
    assert_eq!(set.file.artifacts.max_object_size, ByteSize(64 << 30));
    let shown = set.to_effective_toml();
    let evidence = shown.split("[evidence]").nth(1).unwrap();
    assert!(evidence.starts_with("\nretention = \"0s\""), "{shown}");
    let artifacts = shown.split("[artifacts]").nth(1).unwrap();
    for line in [
        "retention = \"7d\"",
        "max_size = \"64MiB\"",
        "max_object_size = \"64GiB\"",
    ] {
        assert!(artifacts.contains(line), "{line:?} in {shown}");
    }
    for (text, expected) in [
        ("[evidence]\nretention = \"12h\"\n", "evidence.retention"),
        ("[evidence]\nretention = \"3651d\"\n", "evidence.retention"),
        ("[artifacts]\nretention = \"12h\"\n", "artifacts.retention"),
        ("[artifacts]\nmax_size = \"1MiB\"\n", "artifacts.max_size"),
        (
            "[artifacts]\nmax_object_size = \"128GiB\"\n",
            "artifacts.max_object_size",
        ),
        (
            "[artifacts]\nmax_object_size = 512\n",
            "artifacts.max_object_size",
        ),
    ] {
        let err = load_file(text).unwrap_err();
        let ConfigError::Invalid { key, .. } = &err else {
            panic!("{text:?}: {err:?}");
        };
        assert_eq!(key, expected, "{text:?}");
    }
}

// R3.03 test 13: `[session_keys]` parses, prints, keeps its defaults, and
// refuses values out of range. A default_identity naming a ci or unknown
// identity is refused at start (`tests/identity.rs`), where the identities
// are.
#[test]
fn session_key_keys() {
    let defaults = load_file("").unwrap().file;
    assert_eq!(defaults.session_keys.lifetime, Duration::from_hours(1));
    assert_eq!(defaults.session_keys.max_lifetime, Duration::from_hours(24));
    assert_eq!(defaults.session_keys.default_identity, "");
    let set = load_file(
        "[session_keys]\nlifetime = \"10m\"\nmax_lifetime = \"7d\"\ndefault_identity = \"alice\"\n",
    )
    .unwrap();
    assert_eq!(set.file.session_keys.lifetime, Duration::from_mins(10));
    assert_eq!(
        set.file.session_keys.max_lifetime,
        Duration::from_hours(7 * 24)
    );
    assert_eq!(set.file.session_keys.default_identity, "alice");
    let shown = set.to_effective_toml();
    let section = shown.split("[session_keys]").nth(1).unwrap();
    for line in [
        "lifetime = \"10m\"",
        "max_lifetime = \"7d\"",
        "default_identity = \"alice\"",
    ] {
        assert!(section.contains(line), "{line:?} in {shown}");
    }
    for (text, expected) in [
        (
            "[session_keys]\nlifetime = \"30s\"\n",
            "session_keys.lifetime",
        ),
        (
            "[session_keys]\nlifetime = \"4m\"\n",
            "session_keys.lifetime",
        ),
        (
            "[session_keys]\nmax_lifetime = \"4m\"\nlifetime = \"4m\"\n",
            "session_keys.max_lifetime",
        ),
        (
            "[session_keys]\nlifetime = \"25h\"\n",
            "session_keys.lifetime",
        ),
        (
            "[session_keys]\nmax_lifetime = \"8d\"\n",
            "session_keys.max_lifetime",
        ),
        (
            "[session_keys]\nmax_lifetime = \"30s\"\n",
            "session_keys.max_lifetime",
        ),
        (
            "[session_keys]\ndefault_identity = \"Alice\"\n",
            "session_keys.default_identity",
        ),
    ] {
        let err = load_file(text).unwrap_err();
        let ConfigError::Invalid { key, .. } = &err else {
            panic!("{text:?}: {err:?}");
        };
        assert_eq!(key, expected, "{text:?}");
    }
}

// R3.05 test 13: `[executor]` parses, prints, keeps its defaults, and
// refuses values out of range.
#[test]
fn executor_keys() {
    let defaults = load_file("").unwrap().file.executor;
    assert_eq!(defaults.default_wall_time, Duration::from_mins(30));
    assert_eq!(defaults.max_wall_time, Duration::from_hours(6));
    assert_eq!(defaults.queue_timeout, Duration::from_hours(1));
    assert_eq!(defaults.max_attempts, 3);
    assert_eq!(defaults.max_open_jobs, 1000);
    assert_eq!(defaults.job_retention, Duration::from_hours(30 * 24));
    let set = load_file(
        "[executor]\ndefault_wall_time = \"10m\"\nmax_wall_time = \"1d\"\nqueue_timeout = \"2h\"\nmax_attempts = 5\nmax_open_jobs = 50\njob_retention = \"0s\"\n",
    )
    .unwrap();
    let executor = &set.file.executor;
    assert_eq!(executor.default_wall_time, Duration::from_mins(10));
    assert_eq!(executor.max_wall_time, Duration::from_hours(24));
    assert_eq!(executor.max_attempts, 5);
    assert_eq!(executor.max_open_jobs, 50);
    assert!(executor.job_retention.is_zero());
    let shown = set.to_effective_toml();
    let section = shown.split("[executor]").nth(1).unwrap();
    for line in [
        "default_wall_time = \"10m\"",
        "queue_timeout = \"2h\"",
        "max_attempts = 5",
        "max_open_jobs = 50",
        "job_retention = \"0s\"",
    ] {
        assert!(section.contains(line), "{line:?} in {shown}");
    }
    for (text, expected) in [
        ("[executor]\nmax_attempts = 0\n", "executor.max_attempts"),
        ("[executor]\nmax_attempts = 11\n", "executor.max_attempts"),
        (
            "[executor]\ndefault_wall_time = \"7h\"\n",
            "executor.default_wall_time",
        ),
        (
            "[executor]\nmax_wall_time = \"30s\"\ndefault_wall_time = \"10s\"\n",
            "executor.max_wall_time",
        ),
        (
            "[executor]\nqueue_timeout = \"30s\"\n",
            "executor.queue_timeout",
        ),
        ("[executor]\nmax_open_jobs = 0\n", "executor.max_open_jobs"),
        (
            "[executor]\njob_retention = \"12h\"\n",
            "executor.job_retention",
        ),
    ] {
        let err = load_file(text).unwrap_err();
        let ConfigError::Invalid { key, .. } = &err else {
            panic!("{text:?}: {err:?}");
        };
        assert_eq!(key, expected, "{text:?}");
    }
}

// R3.40 14: `[remote] origin` is one https address at a name it serves.
#[test]
fn remote_origin() {
    let with = |origin: &str| {
        load_file(&format!(
            "[remote]\nnames = [\"Mac.example\", \"10.0.0.1\", \"reef.localhost\", \"mac.reef.localhost\"]\norigin = \"{origin}\"\n"
        ))
    };
    for (origin, reason) in [
        ("http://mac.example:7470", "over http only"),
        ("http://reef.localhost:7470", "does not start with https://"),
        ("mac.example:7470", "does not start with"),
        ("https://10.0.0.1:7470", "not a lowercase DNS name"),
        ("https://[::1]:7470", "not a lowercase DNS name"),
        ("https://mac.example:7470/", "no path"),
        ("https://mac.example:7470/repos", "no path"),
        ("https://alice@mac.example", "not a lowercase DNS name"),
        ("https://mac.example:443", "leave it out here"),
        (
            "https://other.example:7470",
            "its host is not in remote.names",
        ),
        ("https://Mac.example:7470", "not a lowercase DNS name"),
        ("https://reef.localhost:7470", "the local web UI's"),
        ("https://mac.reef.localhost:7470", "the local web UI's"),
    ] {
        let err = with(origin).unwrap_err();
        let ConfigError::Invalid {
            key, reason: said, ..
        } = &err
        else {
            panic!("{origin}: {err:?}");
        };
        assert_eq!(key, "remote.origin", "{origin}");
        assert!(
            said.contains(reason) && said.contains(origin),
            "{origin}: {said}"
        );
    }
    for origin in ["https://mac.example:7470", "https://mac.example"] {
        let config = with(origin).unwrap();
        assert_eq!(config.file.remote.origin().unwrap().as_str(), origin);
    }
    assert_eq!(with("").unwrap().file.remote.origin(), None);
}

// R2.18 12: the web UI listens on loopback with a port, nowhere else.
#[test]
fn listen_must_be_loopback() {
    for listen in [
        "0.0.0.0:0",
        "[::]:0",
        "localhost:0",
        "192.168.1.2:0",
        "127.0.0.1",
    ] {
        let err = load_file(&format!("[ui]\nlisten = \"{listen}\"\n")).unwrap_err();
        let ConfigError::Invalid { key, reason, .. } = &err else {
            panic!("{listen}: {err:?}");
        };
        assert_eq!(key, "ui.listen", "{listen}");
        assert!(reason.contains("[remote]"), "{listen}: {reason}");
        assert!(reason.contains(listen), "{listen}: {reason}");
    }
    // R3.43 11: another loopback address is one `localhost` never reaches.
    let err = load_file("[ui]\nlisten = \"127.0.0.2:0\"\n").unwrap_err();
    let ConfigError::Invalid { key, reason, .. } = &err else {
        panic!("{err:?}");
    };
    assert_eq!(key, "ui.listen");
    assert!(
        reason.contains("127.0.0.2:0") && reason.contains("`localhost`"),
        "{reason}"
    );
    for (listen, port) in [
        ("[::1]:0", 0),
        ("127.0.0.1:7878", 7878),
        ("[::1]:7878", 7878),
    ] {
        let config = load_file(&format!("[ui]\nlisten = \"{listen}\"\n")).unwrap();
        assert_eq!(config.file.ui.listen, listen);
        assert_eq!(config.file.ui.listen_port(), Ok(port), "{listen}");
    }
    assert_eq!(load_file("").unwrap().file.ui, UiSection::default());
}

#[test]
fn heartbeat_near_the_default_warns() {
    assert_eq!(load_file("").unwrap().warnings(), Vec::<String>::new());
    let config = load_file("[lease]\ndefault = \"10m\"\nheartbeat = \"5m\"\n").unwrap();
    let warnings = config.warnings();
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].starts_with("lease.heartbeat (5m)"),
        "{warnings:?}"
    );
}

#[test]
fn sizes_and_durations_parse() {
    let config = load_file(
        "[snapshot]\nmax_new_file_size = 4096\n[lease]\ndefault = \"90s\"\ngrace = \"1m\"\n[gc]\nundo_window = \"36h\"\n",
    )
    .unwrap();
    assert_eq!(config.file.snapshot.max_new_file_size, ByteSize(4096));
    assert_eq!(config.file.lease.default, Duration::from_secs(90));
    assert_eq!(config.file.gc.undo_window, Duration::from_hours(36));
    let config = load_file("[snapshot]\nmax_new_file_size = \"16MiB\"\n").unwrap();
    assert_eq!(config.file.snapshot.max_new_file_size, ByteSize(16 << 20));
}

#[test]
fn formats_round_trip() {
    for (value, text) in [
        (Duration::from_millis(500), "500ms"),
        (Duration::from_secs(90), "90s"),
        (Duration::from_secs(60), "60s"),
        (Duration::from_mins(2), "2m"),
        (Duration::from_hours(1), "1h"),
        (Duration::from_mins(30), "30m"),
        (Duration::from_hours(24), "24h"),
        (Duration::from_hours(7 * 24), "7d"),
        (Duration::ZERO, "0s"),
        (Duration::from_nanos(1_500), "1500ns"),
    ] {
        assert_eq!(format_duration(value), text);
        assert_eq!(
            humantime_serde::re::humantime::parse_duration(text).unwrap(),
            value
        );
    }
    for (bytes, text) in [
        (1 << 20, "1MiB"),
        (3 << 30, "3GiB"),
        (1000, "1000B"),
        (0, "0B"),
    ] {
        assert_eq!(ByteSize(bytes).to_string(), text);
        assert_eq!(parse_byte_size(text).unwrap(), bytes);
    }
}

/// Test 6.
#[test]
fn workspace_root_substitutes_the_repo_id() {
    let id = RepoId::generate();
    let tmp = state_dir(None);
    let config = load(&tmp, &PathOverrides::default(), &[]).unwrap();
    assert_eq!(
        config.workspace_root(id),
        tmp.path().join("repos").join(id.to_string()).join("ws")
    );
    let config = load_file("[workspace]\nroot = \"/srv/ws/<repo-id>\"\n").unwrap();
    assert_eq!(
        config.workspace_root(id),
        Path::new("/srv/ws").join(id.to_string())
    );
    let config = load_file("[workspace]\nroot = \"/srv/<repo-short>/ws\"\n").unwrap();
    assert_eq!(
        config.workspace_root(id),
        Path::new("/srv").join(&id.as_hex()[..8]).join("ws")
    );
    let tmp = state_dir(Some("[workspace]\nroot = \"elsewhere/<repo-id>\"\n"));
    let config = load(&tmp, &PathOverrides::default(), &[]).unwrap();
    assert_eq!(
        config.workspace_root(id),
        tmp.path().join("elsewhere").join(id.to_string())
    );
}

/// [`Config::load_with`] on the platform's default state directory
/// `state`, with the home directory `home` and no environment.
fn load_default(state: &Path, home: &Path) -> Result<Config, ConfigError> {
    let (state, home) = (state.to_owned(), home.to_owned());
    Config::load_with(
        &PathOverrides::default(),
        |_| None,
        move || {
            Ok(PlatformDefaults {
                state_dir: state,
                runtime_dir: None,
                home: Some(home),
            })
        },
    )
}

/// #260 acceptance: the default state directory's workspace paths have no
/// space and leave at least 50 bytes for a socket name under
/// [`SOCKET_PATH_MAX`], for a 14-byte user name on macOS and Linux.
#[test]
fn default_workspace_root_fits_a_socket() {
    for (home, state) in [
        (
            "/Users/abcdefghijklmn",
            "/Users/abcdefghijklmn/Library/Application Support/reef",
        ),
        (
            "/home/abcdefghijklmn",
            "/home/abcdefghijklmn/.local/state/reef",
        ),
    ] {
        let config = load_default(Path::new(state), Path::new(home)).unwrap();
        let (repo, ws) = (RepoId::generate(), crate::model::WorkspaceId::generate());
        let path = config.workspace_root(repo).join(ws.as_hex());
        let text = path.to_str().unwrap();
        assert_eq!(
            path,
            Path::new(home)
                .join(".reef")
                .join(&repo.as_hex()[..8])
                .join(ws.as_hex())
        );
        assert!(!text.contains(char::is_whitespace), "{text}");
        assert!(
            SOCKET_PATH_MAX - text.len() >= 50,
            "{text} leaves {} bytes",
            SOCKET_PATH_MAX - text.len()
        );
        assert_eq!(config.workspace_base, Some(Path::new(home).join(".reef")));
        assert_eq!(config.sources["workspace.root"], Source::Default);
        assert_eq!(
            config.workspace_roots(repo),
            [
                config.workspace_root(repo),
                Path::new(state)
                    .join("repos")
                    .join(repo.as_hex())
                    .join("ws")
            ]
        );
    }
}

/// #260: `~/.reef` is the default only for the default state directory and
/// only when `config.toml` sets no root; `config show` prints it resolved,
/// and it loads back.
#[test]
fn default_workspace_root_only_for_the_default_state_dir() {
    let id = RepoId::generate();
    // An explicit state directory keeps its workspaces.
    let tmp = state_dir(None);
    let config = load(&tmp, &PathOverrides::default(), &[]).unwrap();
    let legacy = tmp.path().join("repos").join(id.to_string()).join("ws");
    assert_eq!(config.workspace_root(id), legacy);
    assert_eq!(config.workspace_roots(id), [legacy]);
    assert_eq!(config.workspace_base, None);
    assert_eq!(
        Config::with_defaults(Paths::in_state_dir(tmp.path()).unwrap()).workspace_base,
        None
    );
    // The default state directory without a file: `~/.reef`.
    let state = state_dir(None);
    let config = load_default(state.path(), Path::new("/Users/u")).unwrap();
    assert_eq!(
        config.workspace_root(id),
        Path::new("/Users/u/.reef").join(&id.as_hex()[..8])
    );
    let text = config.to_effective_toml();
    assert!(
        text.contains("root = \"/Users/u/.reef/<repo-short>\"  # source: default"),
        "{text}"
    );
    let back: FileConfig = toml::from_str(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
    assert_eq!(back, config.effective_file());
    // Saved as `config.toml`, it is still Reef's own `~/.reef`.
    let state = state_dir(Some(&text));
    let saved = load_default(state.path(), Path::new("/Users/u")).unwrap();
    assert_eq!(saved.workspace_base, Some(PathBuf::from("/Users/u/.reef")));
    assert_eq!(saved.workspace_root(id), config.workspace_root(id));
    // A configured root wins, and Reef does not own it.
    let state = state_dir(Some("[workspace]\nroot = \"/srv/ws/<repo-short>\"\n"));
    let config = load_default(state.path(), Path::new("/Users/u")).unwrap();
    assert_eq!(
        config.workspace_root(id),
        Path::new("/srv/ws").join(&id.as_hex()[..8])
    );
    assert_eq!(config.workspace_base, None);
    assert_eq!(config.sources["workspace.root"], Source::File);
}

/// Test 7, with the companion: a snapshot written with the daemon's
/// settings records the host and user.
#[test]
fn jj_settings_carry_the_operation_identity() {
    let tmp = state_dir(Some(
        "[identity]\nemail = \"agents@example.com\"\n[snapshot]\nmax_new_file_size = \"2MiB\"\n",
    ));
    let config = load(&tmp, &PathOverrides::default(), &[]).unwrap();
    let host = nix::unistd::gethostname().unwrap().into_string().unwrap();
    assert_eq!(config.operation.hostname, host);
    let settings = config.jj_settings().unwrap();
    assert_eq!(settings.operation_hostname(), host);
    assert_eq!(settings.operation_username(), os_username());
    assert_ne!(settings.operation_username(), "");
    assert_eq!(settings.user_email(), "agents@example.com");
    assert_eq!(
        reef_lib::jj::settings::max_new_file_size(&settings).unwrap(),
        2 << 20
    );

    let root = tmp.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let mut repo =
        pollster::block_on(reef_lib::jj::Repo::init_internal_git(&root, &settings)).unwrap();
    std::fs::write(root.join("a.txt"), "hello\n").unwrap();
    pollster::block_on(repo.snapshot("test")).unwrap();
    let head = &pollster::block_on(repo.op_log(1)).unwrap()[0];
    assert_eq!(head.hostname, host);
    assert_eq!(head.username, os_username());
}

/// Strings toml has to escape or write in another form, and durations and
/// sizes outside the exact-unit defaults, load back unchanged.
#[test]
fn effective_toml_round_trips_odd_values() {
    let tmp = state_dir(Some(concat!(
        "[identity]\nname = 'A \"quoted\" \\ name\twith tab'\nemail = \"a@b\\nc\"\n",
        "[daemon]\nsocket = \"/tmp/it's here.sock\"\n",
        "[lease]\ndefault = \"1h 30m\"\nmax = \"2w\"\ntick = \"1500ms\"\n",
        "[snapshot]\nmax_new_file_size = 1536\n",
        "[workspace]\nroot = \"<state>/ws dir/<repo-id>\"\n",
    )));
    let config = load(&tmp, &PathOverrides::default(), &[]).unwrap();
    let text = config.to_effective_toml();
    let back: FileConfig = toml::from_str(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
    assert_eq!(back, config.effective_file());
    assert_eq!(back.identity.name, "A \"quoted\" \\ name\twith tab");
    assert_eq!(back.lease.default, Duration::from_mins(90));
}

#[test]
fn effective_toml_round_trips() {
    let config = load_file(concat!(
        "[lease]\ndefault = \"2h\"\n[workspace]\nbackend = \"copy\"\n",
        "[[webhooks]]\nname = \"runner\"\nurl = \"http://127.0.0.1:8787/reef\"\n",
        "secret_file = \"/tmp/runner.secret\"\n",
    ))
    .unwrap();
    let text = config.to_effective_toml();
    let back: FileConfig = toml::from_str(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
    assert_eq!(back, config.effective_file());
    assert!(text.contains("default = \"2h\"  # source: file"), "{text}");
    assert!(
        text.contains("backend = \"copy\"  # source: file"),
        "{text}"
    );
    assert!(text.contains("# source: default"), "{text}");
    // Every key in KEYS is printed, under its section, in order.
    let mut printed = Vec::new();
    let mut section = "";
    for line in text.lines() {
        if line == "[[webhooks]]" {
            section = "webhooks";
        } else if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name;
        } else if let Some((key, _)) = line.split_once(" = ") {
            printed.push(format!("{section}.{key}"));
        }
    }
    let expected: Vec<_> = default_sources().into_keys().collect();
    let mut sorted = printed.clone();
    sorted.sort();
    assert_eq!(sorted, expected);
    let in_keys_order: Vec<_> = KEYS
        .iter()
        .flat_map(|(s, keys)| keys.iter().map(move |k| format!("{s}.{k}")))
        .collect();
    assert_eq!(printed, in_keys_order);
}

/// [`KEYS`] lists exactly the fields of [`FileConfig`].
#[test]
fn keys_match_the_struct() {
    let config = Config::with_defaults(Paths::in_state_dir(Path::new("/tmp/reef-k")).unwrap());
    let mut file = config.effective_file();
    file.webhooks.push(WebhookEntry {
        name: "runner".to_owned(),
        url: "http://127.0.0.1:8787/reef".to_owned(),
        secret_file: PathBuf::from("/tmp/runner.secret"),
        repos: Vec::new(),
        harnesses: Vec::new(),
        quote: false,
        delay: Duration::ZERO,
        allow_private: false,
    });
    let table = toml::Table::try_from(file).unwrap();
    let fields: Vec<(String, Vec<String>)> = table
        .iter()
        .map(|(section, value)| {
            let tables: Vec<&toml::Table> = match value {
                toml::Value::Table(table) => vec![table],
                toml::Value::Array(entries) => {
                    entries.iter().filter_map(toml::Value::as_table).collect()
                }
                _ => panic!("{section} is not a table"),
            };
            let mut keys: Vec<_> = tables
                .iter()
                .flat_map(|table| table.keys().cloned())
                .collect();
            keys.sort();
            keys.dedup();
            (section.clone(), keys)
        })
        .collect();
    let mut listed: Vec<(String, Vec<String>)> = KEYS
        .iter()
        .map(|(section, keys)| {
            let mut keys: Vec<_> = keys.iter().map(|k| (*k).to_owned()).collect();
            keys.sort();
            ((*section).to_owned(), keys)
        })
        .collect();
    listed.sort();
    let mut fields = fields;
    fields.sort();
    assert_eq!(fields, listed);
}

/// R2.05 test 8: the thin client and the daemon settle the same paths
/// from the same flags, environment, defaults and file, so `reef` always
/// finds the socket the daemon listens on.
#[test]
fn client_and_daemon_paths_agree() {
    use reef_client::paths::ClientConfig;

    let home = state_dir(None);
    let default_state = home.path().join("default-state");
    let runtime = home.path().join("run");
    let named = state_dir(None);
    let flag_config = named.path().join("flag.toml");
    std::fs::write(&flag_config, "[daemon]\nsocket = \"from-flag-file.sock\"\n").unwrap();
    let named_text = named.path().to_str().unwrap().to_owned();
    let flag_config_text = flag_config.to_str().unwrap().to_owned();
    let files: [Option<&str>; 5] = [
        None,
        Some("[daemon]\nsocket = \"rel.sock\"\n"),
        Some("[daemon]\nsocket = \"/tmp/reef-abs.sock\"\npid_file = \"run/the.pid\"\n"),
        Some("[repo]\nauto_register = false\n"),
        Some("[log]\nkeep_days = 3\n"),
    ];
    let overrides = [
        PathOverrides::default(),
        PathOverrides {
            socket: Some(PathBuf::from("/tmp/reef-flag.sock")),
            ..PathOverrides::default()
        },
        PathOverrides {
            config_file: Some(flag_config.clone()),
            ..PathOverrides::default()
        },
    ];
    let envs: [&[(&str, &str)]; 4] = [
        &[],
        &[(SOCKET_ENV, "/tmp/reef-env.sock")],
        &[(STATE_DIR_ENV, &named_text)],
        &[(CONFIG_ENV, &flag_config_text)],
    ];
    for runtime_dir in [None, Some(runtime.as_path())] {
        for file in files {
            // The default state directory's file.
            std::fs::create_dir_all(&default_state).unwrap();
            let path = default_state.join("config.toml");
            match file {
                Some(text) => std::fs::write(&path, text).unwrap(),
                None => drop(std::fs::remove_file(&path)),
            }
            for overrides in &overrides {
                for vars in envs {
                    let vars: HashMap<&str, OsString> = vars
                        .iter()
                        .map(|(name, value)| (*name, OsString::from(value)))
                        .collect();
                    let defaults = || {
                        Ok(PlatformDefaults {
                            state_dir: default_state.clone(),
                            runtime_dir: runtime_dir.map(Path::to_owned),
                            home: None,
                        })
                    };
                    let daemon =
                        Config::load_with(overrides, |name| vars.get(name).cloned(), defaults)
                            .unwrap();
                    let client = ClientConfig::load_with(
                        overrides,
                        |name| vars.get(name).cloned(),
                        defaults,
                    )
                    .unwrap();
                    let case = format!("{file:?} {overrides:?} {vars:?} {runtime_dir:?}");
                    assert_eq!(client.state_dir, daemon.paths.state_dir, "{case}");
                    assert_eq!(client.socket, daemon.paths.socket, "{case}");
                    assert_eq!(client.pid, daemon.paths.pid, "{case}");
                    assert_eq!(client.config_file, daemon.paths.config_file, "{case}");
                    assert_eq!(
                        client.auto_register, daemon.file.repo.auto_register,
                        "{case}"
                    );
                }
            }
        }
    }
}

/// `[build]` (#271): defaults, each key, bounds, and `config show`.
#[test]
fn build_section() {
    let defaults = load_file("").unwrap();
    assert_eq!(defaults.file.build, BuildSection::default());
    assert!(defaults.file.build.limit);
    assert_eq!(defaults.file.build.jobs, BuildJobs::Auto);
    assert_eq!(defaults.file.build.nice, 10);
    assert!(
        defaults
            .to_effective_toml()
            .contains("jobs = \"auto\"  # source: default")
    );

    let set = load_file(
        "[build]\nlimit = false\njobs = 6\nnice = 0\nmake_jobserver = true\ncargo_config = false\n",
    )
    .unwrap();
    assert_eq!(
        set.file.build,
        BuildSection {
            limit: false,
            jobs: BuildJobs::Count(6),
            nice: 0,
            make_jobserver: true,
            cargo_config: false,
        }
    );
    let shown = set.to_effective_toml();
    assert!(shown.contains("jobs = 6  # source: file"), "{shown}");
    assert!(shown.contains("limit = false  # source: file"), "{shown}");
    // What `config show` prints loads back.
    let reloaded = load_file(&shown).unwrap();
    assert_eq!(reloaded.file.build, set.file.build);

    let err = load_file("[build]\nnice = 20\n").unwrap_err();
    let ConfigError::Invalid { key, .. } = &err else {
        panic!("{err:?}");
    };
    assert_eq!(key, "build.nice");
    for text in [
        "[build]\njobs = 0\n",
        "[build]\njobs = 1025\n",
        "[build]\njobs = \"many\"\n",
        "[build]\njobs = -1\n",
    ] {
        assert!(load_file(text).is_err(), "{text}");
    }
    assert_eq!(
        load_file("[build]\njobs = 1024\n").unwrap().file.build.jobs,
        BuildJobs::Count(1024)
    );
    let err = load_file("[build]\nworkers = 2\n").unwrap_err();
    let ConfigError::UnknownKey { key, .. } = &err else {
        panic!("{err:?}");
    };
    assert_eq!(key, "build.workers");
}

// #346: the web UI's port is fixed in the default state directory, whose
// origin a policy pins, and the kernel's in any other; a file wins.
#[test]
fn the_web_ui_port_is_fixed_in_the_default_state_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let listen = || load_default(&state, tmp.path()).unwrap().file.ui.listen;
    assert_eq!(listen(), "127.0.0.1:17333");
    std::fs::write(state.join("config.toml"), "[ui]\nenabled = true\n").unwrap();
    assert_eq!(listen(), "127.0.0.1:17333");
    for set in ["127.0.0.1:0", "[::1]:7878"] {
        let text = format!("[ui]\nlisten = \"{set}\"\n");
        std::fs::write(state.join("config.toml"), text).unwrap();
        assert_eq!(listen(), set);
    }

    let other = tempfile::tempdir().unwrap();
    let config = load(&other, &PathOverrides::default(), &[]).unwrap();
    assert_eq!(config.file.ui.listen, "127.0.0.1:0");
    let paths = Paths::in_state_dir(other.path()).unwrap();
    assert_eq!(Config::with_defaults(paths).file.ui.listen, "127.0.0.1:0");
}

// Test 14.
#[test]
fn webhooks_parse_and_default() {
    let config = load_file(concat!(
        "[[webhooks]]\n",
        "name = \"runner\"\n",
        "url = \"http://127.0.0.1:8787/reef\"\n",
        "secret_file = \"/Users/alice/.config/reef/runner.secret\"\n",
        "[[webhooks]]\n",
        "name = \"second\"\n",
        "url = \"https://runner.example.com/hook\"\n",
        "secret_file = \"/Users/alice/.config/reef/second.secret\"\n",
        "repos = [\"a3dda866c7e8f343\"]\n",
        "harnesses = [\"claude-code\"]\n",
        "quote = true\n",
        "delay = \"2m\"\n",
        "allow_private = true\n",
    ))
    .unwrap();
    assert_eq!(config.file.webhooks.len(), 2);
    assert_eq!(
        config.file.webhooks[0],
        WebhookEntry {
            name: "runner".to_owned(),
            url: "http://127.0.0.1:8787/reef".to_owned(),
            secret_file: PathBuf::from("/Users/alice/.config/reef/runner.secret"),
            repos: Vec::new(),
            harnesses: Vec::new(),
            quote: false,
            delay: Duration::ZERO,
            allow_private: false,
        }
    );
    assert!(config.file.webhooks[1].quote);
    assert_eq!(config.file.webhooks[1].delay, Duration::from_mins(2));
    assert!(config.file.webhooks[1].allow_private);
    assert_eq!(config.file.webhooks[1].repos, ["a3dda866c7e8f343"]);
    assert_eq!(config.file.webhooks[1].harnesses, ["claude-code"]);
}

// Test 15.
#[test]
fn webhook_config_refusals() {
    const URL: &str = "https://runner.example.com/x";
    const SECRET: &str = "/Users/alice/runner.secret";
    let entry = |name: &str, url: &str, secret_file: &str, extra: &str| {
        format!(
            "[[webhooks]]\nname = \"{name}\"\nurl = \"{url}\"\nsecret_file = \"{secret_file}\"\n{extra}"
        )
    };
    let nine = (0..9)
        .map(|index| entry(&format!("runner-{index}"), URL, SECRET, ""))
        .collect::<String>();
    let err = load_file(&nine).unwrap_err();
    let ConfigError::Invalid { key, reason, .. } = &err else {
        panic!("{err:?}");
    };
    assert_eq!(key, "webhooks");
    assert_eq!(reason, "at most 8 entries");

    let duplicate = format!(
        "{}{}",
        entry("runner", URL, SECRET, ""),
        entry("runner", URL, SECRET, "")
    );
    let err = load_file(&duplicate).unwrap_err();
    let ConfigError::Invalid { key, .. } = &err else {
        panic!("{err:?}");
    };
    assert_eq!(key, "webhooks[1].name");

    let long_harness = format!("harnesses = [\"{}\"]\n", "a".repeat(65));
    for (text, expected) in [
        (entry("Name!", URL, SECRET, ""), "webhooks[0].name"),
        (
            entry("runner", "http://example.com/x", SECRET, ""),
            "webhooks[0].url",
        ),
        (
            entry("runner", URL, "runner.secret", ""),
            "webhooks[0].secret_file",
        ),
        (
            entry("runner", URL, SECRET, "delay = \"2h\"\n"),
            "webhooks[0].delay",
        ),
        (
            entry("runner", URL, SECRET, "repos = [\"\"]\n"),
            "webhooks[0].repos",
        ),
        (
            entry("runner", URL, SECRET, "harnesses = [\"\"]\n"),
            "webhooks[0].harnesses",
        ),
        (
            entry("runner", URL, SECRET, &long_harness),
            "webhooks[0].harnesses",
        ),
    ] {
        let err = load_file(&text).unwrap_err();
        let ConfigError::Invalid { key, reason, .. } = &err else {
            panic!("{text:?}: {err:?}");
        };
        assert_eq!(key, expected, "{text:?}");
        if expected == "webhooks[0].url" {
            assert!(reason.contains("scheme"), "{reason}");
        }
    }

    let unknown = format!(
        "{}{}",
        entry("runner", URL, SECRET, ""),
        "[[webhooks]]\nname = \"second\"\nurl = \"https://runner.example.com/y\"\n\
         secret_file = \"/Users/alice/second.secret\"\nsecret = \"no\"\n",
    );
    let err = load_file(&unknown).unwrap_err();
    let ConfigError::UnknownKey { key, .. } = &err else {
        panic!("{err:?}");
    };
    assert_eq!(key, "webhooks[1].secret");
}

/// `[git] memory_limit` unset: three quarters of the machine's memory in
/// whole GiB, never less than 4 GiB. The setting overrides it.
#[test]
fn the_git_memory_limit_follows_the_machine() {
    const GIB: u64 = 1 << 30;
    assert_eq!(default_memory_limit(512 * GIB), ByteSize(384 * GIB));
    assert_eq!(default_memory_limit(16 * GIB), ByteSize(12 * GIB));
    assert_eq!(default_memory_limit(15 * GIB), ByteSize(11 * GIB));
    assert_eq!(default_memory_limit(4 * GIB), ByteSize(4 * GIB));
    assert_eq!(default_memory_limit(GIB), ByteSize(4 * GIB));
}
