//! Postgres servers of a test's own, on Unix sockets in a temporary directory,
//! for what the shared server cannot be set to do: a standby, or commits that
//! wait for one.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// They name socket files in the servers' own directory: nothing listens on
/// TCP.
pub(crate) const OLD: u16 = 5401;
pub(crate) const NEW: u16 = 5402;

/// Settings added to `data`'s own, the later of two winning.
fn configure(data: &Path, settings: &str) {
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(data.join("postgresql.auto.conf"))
        .unwrap();
    file.write_all(settings.as_bytes()).unwrap();
}

/// A primary, and maybe its standby, stopped and removed on drop.
pub(crate) struct Servers {
    bin: PathBuf,
    dir: tempfile::TempDir,
}

impl Drop for Servers {
    fn drop(&mut self) {
        for data in ["standby", "primary"] {
            drop(
                Command::new(self.bin.join("pg_ctl"))
                    .args(["-m", "immediate", "stop", "-D"])
                    .arg(self.dir.path().join(data))
                    .output(),
            );
        }
    }
}

/// `$PG_BIN`, or else what `pg_config` names, or else the newest server Debian
/// has: its `pg_config` may be a client library's, of a version with no server.
fn bin() -> Option<PathBuf> {
    let has_server = |dir: &PathBuf| dir.join("initdb").is_file();
    if let Some(named) = std::env::var_os("PG_BIN") {
        return Some(PathBuf::from(named)).filter(has_server);
    }
    let configured = Command::new("pg_config")
        .arg("--bindir")
        .output()
        .ok()
        .and_then(|found| String::from_utf8(found.stdout).ok())
        .map(|path| PathBuf::from(path.trim()));
    configured.filter(has_server).or_else(|| {
        std::fs::read_dir("/usr/lib/postgresql")
            .ok()?
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let version: u32 = entry.file_name().to_str()?.parse().ok()?;
                Some((version, entry.path().join("bin"))).filter(|(_, bin)| has_server(bin))
            })
            .max()
            .map(|(_, bin)| bin)
    })
}

impl Servers {
    /// A primary on [`OLD`]; `None` where there is no `initdb`.
    pub(crate) fn primary() -> Option<Self> {
        let bin = bin()?;
        // Under /tmp: a socket's path has about 100 bytes to fit in.
        let dir = tempfile::Builder::new()
            .prefix("reef-pg.")
            .tempdir_in("/tmp")
            .unwrap();
        let servers = Self { bin, dir };
        let primary = servers.dir().join("primary");
        servers.run(
            "initdb",
            &["-U", "postgres", "--auth=trust", "-D"],
            &primary,
        );
        servers.start(&primary, OLD);
        Some(servers)
    }

    /// A primary on [`OLD`] and its standby on [`NEW`].
    pub(crate) fn pair() -> Option<Self> {
        let servers = Self::primary()?;
        let standby = servers.dir().join("standby");
        servers.run(
            "pg_basebackup",
            &[
                "-h",
                servers.dir().to_str().unwrap(),
                "-p",
                &OLD.to_string(),
                "-U",
                "postgres",
                "-R",
                "-D",
            ],
            &standby,
        );
        servers.start(&standby, NEW);
        Some(servers)
    }

    /// `program` of the servers' version, as the superuser of the one on
    /// `port`.
    pub(crate) fn command(&self, program: &str, port: u16) -> Command {
        let mut command = Command::new(self.bin.join(program));
        command
            .arg("-h")
            .arg(self.dir())
            .args(["-p", &port.to_string(), "-U", "postgres"]);
        command
    }

    pub(crate) fn dir(&self) -> &Path {
        self.dir.path()
    }

    fn run(&self, program: &str, arguments: &[&str], data: &Path) {
        let done = Command::new(self.bin.join(program))
            .args(arguments)
            .arg(data)
            .output()
            .unwrap();
        assert!(
            done.status.success(),
            "{program}: {}",
            String::from_utf8_lossy(&done.stderr)
        );
    }

    fn start(&self, data: &Path, port: u16) {
        let options = format!(
            "-c listen_addresses='' -c unix_socket_directories='{}' -c port={port}",
            self.dir().display()
        );
        // The server keeps what `pg_ctl` writes to open, so nothing is piped.
        let started = Command::new(self.bin.join("pg_ctl"))
            .arg("-D")
            .arg(data)
            .arg("-l")
            .arg(data.with_extension("log"))
            .args(["-w", "-o", &options, "start"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(started.success(), "{} did not start", data.display());
    }

    /// Restarts the primary archiving its log, and takes a base backup: what a
    /// later [`Servers::recover_to`] starts from.
    pub(crate) fn back_up(&self) {
        let archive = self.dir().join("archive");
        std::fs::create_dir(&archive).unwrap();
        let primary = self.dir().join("primary");
        configure(
            &primary,
            &format!(
                "archive_mode = on\narchive_command = 'cp %p {}/%f'\n",
                archive.display()
            ),
        );
        self.stop(&primary);
        self.start(&primary, OLD);
        self.run(
            "pg_basebackup",
            &[
                "-h",
                self.dir().to_str().unwrap(),
                "-p",
                &OLD.to_string(),
                "-U",
                "postgres",
                "-c",
                "fast",
                "-D",
            ],
            &self.dir().join("base"),
        );
    }

    /// Puts the primary back to the restore point `name`: the base backup,
    /// replayed from the archive up to there, at the address it had.
    pub(crate) fn recover_to(&self, name: &str) {
        let primary = self.dir().join("primary");
        // Closes the log's last file, which the server archives as it stops.
        let switched = self
            .command("psql", OLD)
            .args(["-XAtc", "SELECT pg_switch_wal()"])
            .output()
            .unwrap();
        assert!(switched.status.success(), "{switched:?}");
        self.stop(&primary);
        std::fs::rename(&primary, self.dir().join("lost")).unwrap();
        let copied = Command::new("cp")
            .arg("-Rp")
            .arg(self.dir().join("base"))
            .arg(&primary)
            .status()
            .unwrap();
        assert!(copied.success());
        configure(
            &primary,
            &format!(
                "archive_mode = off\nrestore_command = 'cp {}/%f %p'\n\
                 recovery_target_name = '{name}'\nrecovery_target_action = 'promote'\n",
                self.dir().join("archive").display()
            ),
        );
        std::fs::write(primary.join("recovery.signal"), "").unwrap();
        self.start(&primary, OLD);
        // It takes connections while it still replays.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let asked = self
                .command("psql", OLD)
                .args(["-XAtc", "SELECT pg_is_in_recovery()"])
                .output()
                .unwrap();
            if asked.stdout.trim_ascii() == b"f" {
                break;
            }
            assert!(Instant::now() < deadline, "still in recovery: {asked:?}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn stop(&self, data: &Path) {
        let stopped = Command::new(self.bin.join("pg_ctl"))
            .args(["-m", "fast", "-w", "stop", "-D"])
            .arg(data)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(stopped.success(), "{} did not stop", data.display());
    }

    pub(crate) fn socket(&self, port: u16) -> PathBuf {
        self.dir().join(format!(".s.PGSQL.{port}"))
    }

    pub(crate) fn superuser(&self, port: u16, database: &str) -> tokio_postgres::Config {
        let mut config = tokio_postgres::Config::new();
        config
            .host_path(self.dir())
            .port(port)
            .user("postgres")
            .dbname(database);
        config
    }
}

pub(crate) async fn session(config: &tokio_postgres::Config) -> tokio_postgres::Client {
    let (client, connection) = config.connect(tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(connection);
    client
}
