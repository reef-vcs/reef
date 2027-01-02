//! SSH, through the user's `ssh` program, started as git starts it: its
//! configuration, agents, hardware keys and jump hosts keep working. Reef
//! has no SSH client of its own.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread::JoinHandle;

use gix::protocol::transport::Protocol;
use gix::protocol::transport::client::git::ConnectMode;
use gix::protocol::transport::client::git::blocking_io::Connection;

use super::Failure;
use super::settings::{Config, Env, Target};

/// The most of ssh's standard error kept for an error, from its end.
const MOST_SAID: usize = 4 << 10;

/// The connection gitoxide talks over.
pub(super) type Stream = Connection<ChildStdout, ChildStdin>;

/// The running `ssh`.
pub(super) struct Session {
    child: Child,
    said: Option<JoinHandle<Vec<u8>>>,
    program: String,
}

/// How the command git would run takes its options.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Variant {
    /// OpenSSH's.
    Ssh,
    /// Only the host and the command.
    Simple,
}

/// What runs: a shell command line, or a program of its own (`GIT_SSH`).
struct Program {
    command: String,
    shell: bool,
}

impl Program {
    fn chosen(config: &Config, env: Env<'_>) -> Program {
        let variable = |name: &str| {
            env(name)
                .map(|value| value.to_string_lossy().into_owned())
                .filter(|value| !value.is_empty())
        };
        let shell = variable("GIT_SSH_COMMAND")
            .or_else(|| config.last("core", "sshcommand").map(str::to_owned));
        match (shell, variable("GIT_SSH")) {
            (Some(command), _) => Program {
                command,
                shell: true,
            },
            (None, Some(command)) => Program {
                command,
                shell: false,
            },
            (None, None) => Program {
                command: "ssh".to_owned(),
                shell: true,
            },
        }
    }

    /// The program's own name in the command line.
    fn name(&self) -> &str {
        if self.shell {
            self.command.split_whitespace().next().unwrap_or_default()
        } else {
            &self.command
        }
    }

    fn command(&self) -> Command {
        if self.shell {
            let mut command = Command::new("/bin/sh");
            command
                .arg("-c")
                .arg(format!("{} \"$@\"", self.command))
                .arg(&self.command);
            command
        } else {
            Command::new(&self.command)
        }
    }

    /// Whether the program is nowhere to be found. A command line that
    /// starts with something the shell reads first is left to the shell.
    fn missing(&self, env: Env<'_>) -> bool {
        let name = self.name();
        let shell_reads = self.shell && name.contains(['=', '$', '"', '\'', '~', '`', '(', '{']);
        if shell_reads {
            return false;
        }
        if name.contains('/') {
            !std::path::Path::new(name).exists()
        } else {
            super::on_path(name, env).is_none()
        }
    }
}

/// Starts `git-upload-pack` for `target` over ssh.
pub(super) fn connect(
    config: &Config,
    target: &Target,
    version: Protocol,
    env: Env<'_>,
) -> Result<(Stream, Session), Failure> {
    let program = Program::chosen(config, env);
    if program.missing(env) {
        return Err(Failure::NoSsh(program.name().to_owned()));
    }
    let url = &target.url;
    let host = url.host().unwrap_or_default().to_owned();
    let destination = match url.user() {
        Some(user) => format!("{user}@{host}"),
        None => host.clone(),
    };
    let mut path = String::from_utf8_lossy(&url.path).into_owned();
    if path.starts_with("/~") {
        path.remove(0);
    }
    // An option in place of a name would run what the URL says.
    for (what, value) in [("hostname", &destination), ("pathname", &path)] {
        if value.starts_with('-') {
            return Err(Failure::git(format!(
                "fatal: strange {what} '{value}' blocked"
            )));
        }
    }
    if host.is_empty() || path.is_empty() {
        return Err(Failure::git(format!(
            "fatal: the remote's URL '{}' names no host and repository",
            target.text
        )));
    }

    let port = url.port.map(|port| port.to_string());
    let variant = variant(&program, config, env, port.as_deref(), &destination);
    let mut command = program.command();
    command.env_remove("GIT_PROTOCOL");
    if variant == Variant::Ssh {
        if version != Protocol::V0 {
            command.args(["-o", "SendEnv=GIT_PROTOCOL"]);
            command.env("GIT_PROTOCOL", format!("version={}", version as u8));
        }
        if let Some(port) = &port {
            command.args(["-p", port]);
        }
    } else if port.is_some() {
        return Err(Failure::git(
            "fatal: ssh variant 'simple' does not support setting port".to_owned(),
        ));
    }
    let mut child = command
        .arg(&destination)
        .arg(format!("git-upload-pack {}", quoted(&path)))
        .env_remove(super::ENV)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| Failure::NoSsh(program.name().to_owned()))?;
    let (Some(input), Some(output), Some(errors)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(Failure::git("fatal: cannot talk to ssh".to_owned()));
    };
    let stream = Connection::new(
        output,
        input,
        version,
        path,
        None::<(String, Option<u16>)>,
        ConnectMode::Process,
        false,
    )
    .custom_url(Some(target.text.as_str().into()));
    let session = Session {
        child,
        said: Some(std::thread::spawn(move || tail(errors))),
        program: program.name().to_owned(),
    };
    Ok((stream, session))
}

fn variant(
    program: &Program,
    config: &Config,
    env: Env<'_>,
    port: Option<&str>,
    destination: &str,
) -> Variant {
    let chosen = env("GIT_SSH_VARIANT")
        .map(|value| value.to_string_lossy().into_owned())
        .or_else(|| config.last("ssh", "variant").map(str::to_owned));
    match chosen.as_deref() {
        Some("ssh") => return Variant::Ssh,
        Some("simple") => return Variant::Simple,
        _ => {}
    }
    if std::path::Path::new(program.name())
        .file_name()
        .is_some_and(|name| name == "ssh")
    {
        return Variant::Ssh;
    }
    // git asks a program it does not know to print its configuration, which
    // OpenSSH's options can.
    let mut probe = program.command();
    probe.arg("-G");
    if let Some(port) = port {
        probe.args(["-p", port]);
    }
    let knows = probe
        .arg(destination)
        .env_remove(super::ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if knows { Variant::Ssh } else { Variant::Simple }
}

/// `text` as one word of the server's shell, as git quotes it.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''").replace('!', r"'\!'"))
}

/// The last [`MOST_SAID`] bytes of `from`, read to its end.
fn tail(mut from: impl std::io::Read) -> Vec<u8> {
    let mut kept = VecDeque::new();
    let mut buffer = [0; 4096];
    while let Ok(read @ 1..) = from.read(&mut buffer) {
        kept.extend(&buffer[..read]);
        let over = kept.len().saturating_sub(MOST_SAID);
        kept.drain(..over);
    }
    kept.into()
}

impl Session {
    /// Waits for ssh, whose input the caller has closed.
    pub(super) fn end(mut self) {
        let _ = self.child.wait();
    }

    /// Why a connection over ssh failed: what ssh and the server said, and
    /// git's line for it. The caller has closed ssh's input.
    pub(super) fn failure(mut self, why: &str) -> Failure {
        let status = self.child.wait().ok();
        if status.and_then(|status| status.code()) == Some(127) {
            return Failure::NoSsh(self.program);
        }
        let said = self
            .said
            .take()
            .and_then(|said| said.join().ok())
            .unwrap_or_default();
        let mut text = String::from_utf8_lossy(&said).trim_end().to_owned();
        if !text.is_empty() {
            text.push('\n');
        }
        // ssh's own failures are 255; anything else got through to the
        // server, and what it answered says more.
        if status.and_then(|status| status.code()) == Some(0) {
            let _ = write!(text, "fatal: {why}");
        } else {
            text.push_str("fatal: Could not read from remote repository.");
        }
        Failure::git(text)
    }
}
