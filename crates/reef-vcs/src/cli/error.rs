//! How a command fails. Every variant has an [`ErrorKind`], which is the
//! exit code (README, CLI: `InvalidArgument` 2, `NotFound` 3,
//! `AlreadyExists` 4, `Conflict` 5, `Unavailable` 6, `PermissionDenied` 7,
//! `Io` 8, `Unsupported` 9, `Internal` 1) and the `kind` of the JSON error
//! object, and may have an [`Advice`]: the `hint` and `next` of ADR 0025.
//! A daemon error's `reason` (R2.01) is the JSON error object's `reason`.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::time::Duration;

use reef_client::ClientError;
use reef_client::logging::LoggingError;
use reef_client::paths::PathsError;
use reef_error::{Advice, Classify, ErrorKind, classify_by_source};

/// A failed command.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CliError {
    /// The daemon answered with an error, or the connection failed. The
    /// daemon's message is already its whole chain.
    #[error(transparent)]
    Daemon(ClientError),
    /// A daemon error with the CLI's own advice for its reason, which the
    /// daemon could not give because it does not know the command (R2.27):
    /// kind, reason, message and metadata the error's.
    #[error("{error}")]
    Advised {
        /// The daemon's error, boxed: it holds the status.
        error: Box<ClientError>,
        /// The CLI's advice in place of the daemon's.
        advice: Advice,
    },
    /// A check the CLI makes before its call, with the reason the daemon
    /// would have given (R2.27), such as a path outside the workspace.
    #[error("{message}")]
    Precheck {
        /// The kind, and so the exit code.
        kind: ErrorKind,
        /// The reason, as the daemon names it.
        reason: &'static str,
        /// The message.
        message: String,
        /// How to fix it.
        advice: Advice,
    },
    /// A request field the CLI refused, named in the error's metadata as
    /// `field` (R2.26's provider input).
    #[error("{message}")]
    Input {
        /// The reason.
        reason: &'static str,
        /// The message.
        message: String,
        /// The field, as the request names it.
        field: &'static str,
        /// How to fix it.
        advice: Advice,
    },
    /// The running daemon is another version and cannot serve this reef,
    /// and was not restarted: it has active workspaces, or autostart is off
    /// (R2.01).
    #[error("{error}")]
    OldDaemon {
        /// [`ClientError::Incompatible`], boxed: it holds the status.
        error: Box<ClientError>,
        /// `reef daemon stop`, with the global flags that chose the socket.
        stop: Vec<String>,
        /// The daemon's active workspaces.
        active_workspaces: u32,
    },
    /// Nothing answers on the socket and autostart is off.
    #[error("daemon is not running at {}", socket.display())]
    NotRunning {
        /// The socket.
        socket: PathBuf,
        /// The `reef daemon start` that starts it, with the global flags
        /// that chose the socket.
        start: Vec<String>,
        /// Whether `--no-autostart` is why it was not started; `daemon
        /// status` and `stop` never start one.
        autostart_off: bool,
    },
    /// Starting the daemon failed.
    #[error("could not start the daemon: {reason}")]
    Autostart {
        /// What went wrong.
        reason: String,
    },
    /// The daemon did not answer within `--timeout`.
    #[error(
        "the daemon did not answer within {} (--timeout); it may still finish the request",
        humantime::format_duration(*after)
    )]
    Timeout {
        /// The deadline.
        after: Duration,
    },
    /// A migration check did not answer within `--timeout`.
    #[error(
        "the check did not finish within {} (--timeout); it was cancelled, and nothing changed",
        humantime::format_duration(*after)
    )]
    CheckTimeout {
        /// The deadline.
        after: Duration,
    },
    /// `reef repo export` did not finish within `--timeout`.
    #[error(
        "the export did not finish within {} (--timeout); it was cancelled",
        humantime::format_duration(*after)
    )]
    ExportTimeout {
        /// The deadline.
        after: Duration,
    },
    /// A workspace create did not answer within its deadline (#188).
    #[error(
        "the daemon did not create the workspace within {} (--timeout); a base checkout it started goes on",
        humantime::format_duration(*after)
    )]
    CreateTimeout {
        /// The deadline.
        after: Duration,
    },
    /// The configuration did not load.
    #[error("load the daemon's configuration")]
    Config(#[source] PathsError),
    /// No `reef-daemon` beside `reef` or on `PATH`: `reef` contains no
    /// daemon (R2.05).
    #[error(
        "no reef-daemon beside {} or on PATH",
        beside.as_deref().map_or_else(|| "reef".into(), |dir| dir.display().to_string())
    )]
    NoDaemonBinary {
        /// The directory `reef` runs from.
        beside: Option<PathBuf>,
    },
    /// A `reef-daemon` offline command (`config show`, `restore`) failed
    /// and printed its error object.
    #[error("{message}")]
    Helper {
        /// The kind, and so the exit code.
        kind: ErrorKind,
        /// The error's reason, when it has one.
        reason: String,
        /// Its whole chain.
        message: String,
        /// How to fix it.
        advice: Option<Advice>,
    },
    /// A `reef-daemon` offline command failed without printing an error
    /// object.
    #[error("{} failed ({status}) without reporting why", program.display())]
    HelperFailed {
        /// The program.
        program: PathBuf,
        /// How it exited.
        status: ExitStatus,
    },
    /// Logging could not be set up.
    #[error("initialize logging")]
    Logging(#[source] LoggingError),
    /// The async runtime could not start.
    #[error("start the async runtime")]
    Runtime(#[source] io::Error),
    /// `ws run` could not install its signal handlers.
    #[error("install signal handlers")]
    Signals(#[source] io::Error),
    /// A command refused with a kind of its own, such as `repo migrate`
    /// without `--check` (`Unsupported`).
    #[error("{message}")]
    Refused {
        /// The kind, and so the exit code.
        kind: ErrorKind,
        /// The message.
        message: String,
        /// How to fix it, if the command knows.
        advice: Option<Advice>,
    },
    /// The command line is valid to clap but not to the command.
    #[error("{0}")]
    Usage(String),
    /// A local file operation failed.
    #[error("{op} {}", path.display())]
    Io {
        /// What was being done, such as `read`.
        op: &'static str,
        /// The file.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// Writing the command's output failed.
    #[error("write to stdout")]
    Stdout(#[source] io::Error),
}

impl CliError {
    /// How to fix the failure, when that is known: the daemon's advice for
    /// its own errors, the command's for the rest.
    pub(crate) fn advice(&self) -> Option<Advice> {
        match self {
            Self::Daemon(ClientError::InvalidAgent(_)) => Some(Advice::hint(format!(
                "An agent name is visible ASCII, at most {} bytes (--agent or REEF_AGENT).",
                reef_api::AGENT_MAX_BYTES
            ))),
            Self::Daemon(error) => error.advice(),
            Self::Advised { advice, .. }
            | Self::Precheck { advice, .. }
            | Self::Input { advice, .. } => Some(advice.clone()),
            Self::NotRunning {
                start,
                autostart_off,
                ..
            } => Some(Advice {
                hint: if *autostart_off {
                    "Start the daemon, or drop --no-autostart to let any command start it."
                } else {
                    "Start the daemon."
                }
                .to_owned(),
                next: start.clone(),
            }),
            Self::OldDaemon {
                stop,
                active_workspaces,
                ..
            } => Some(Advice {
                hint: if *active_workspaces == 0 {
                    "This reef is not the running daemon's version; stop the daemon and the next command starts the matching one.".to_owned()
                } else {
                    format!(
                        "This reef is not the running daemon's version, which has {active_workspaces} active workspace{}; stop it when they are done and the next command starts the matching one.",
                        if *active_workspaces == 1 { "" } else { "s" }
                    )
                },
                next: stop.clone(),
            }),
            Self::Refused { advice, .. } | Self::Helper { advice, .. } => advice.clone(),
            Self::NoDaemonBinary { .. } => Some(Advice::hint(
                "Install reef-daemon beside reef: the release tarball, install.sh and Homebrew ship both; from source, `cargo install --git https://github.com/reef-vcs/reef reef-vcs reef-daemon`.",
            )),
            Self::Timeout { .. } => Some(Advice::hint(
                "Retry with a longer --timeout; the request may have finished anyway. A create that timed out keeps no workspace: the daemon undoes it, or releases it if it finished, so run it again.",
            )),
            Self::CheckTimeout { .. } | Self::ExportTimeout { .. } => {
                Some(Advice::hint("Run it again with a longer --timeout."))
            }
            Self::CreateTimeout { .. } => Some(Advice::hint(
                "A create that builds the base cache (the first in a repository, and on overlay or copy each new tree) checks the whole tree out, which can take minutes on a large one and goes on after the CLI quits: run the command again, which waits for that checkout instead of starting another, or pass a longer --timeout.",
            )),
            _ => None,
        }
    }

    /// The process's exit code.
    pub(crate) fn exit_code(&self) -> u8 {
        self.kind().exit_code()
    }

    /// The daemon's `ErrorDetail.reason`, empty when there is none.
    pub(crate) fn reason(&self) -> &str {
        match self {
            Self::Daemon(error) => error.reason(),
            Self::OldDaemon { error, .. } | Self::Advised { error, .. } => error.reason(),
            Self::Helper { reason, .. } => reason,
            Self::Precheck { reason, .. } | Self::Input { reason, .. } => reason,
            _ => "",
        }
    }

    /// The daemon's `ErrorDetail.metadata`, empty when there is none
    /// (R2.27).
    pub(crate) fn metadata(&self) -> Cow<'_, BTreeMap<String, String>> {
        match self {
            Self::Daemon(error) => Cow::Borrowed(error.metadata()),
            Self::OldDaemon { error, .. } | Self::Advised { error, .. } => {
                Cow::Borrowed(error.metadata())
            }
            Self::Input { field, .. } => {
                Cow::Owned(BTreeMap::from([("field".to_owned(), (*field).to_owned())]))
            }
            _ => Cow::Owned(BTreeMap::new()),
        }
    }
}

impl Classify for CliError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Daemon(error) => error.kind(),
            Self::OldDaemon { error, .. } | Self::Advised { error, .. } => error.kind(),
            Self::NotRunning { .. }
            | Self::Autostart { .. }
            | Self::Timeout { .. }
            | Self::CheckTimeout { .. }
            | Self::ExportTimeout { .. }
            | Self::CreateTimeout { .. } => ErrorKind::Unavailable,
            Self::Config(error) => error.kind(),
            Self::Logging(error) => error.kind(),
            Self::Runtime(_) | Self::Signals(_) | Self::HelperFailed { .. } => ErrorKind::Internal,
            Self::Refused { kind, .. }
            | Self::Helper { kind, .. }
            | Self::Precheck { kind, .. } => *kind,
            Self::NoDaemonBinary { .. } => ErrorKind::NotFound,
            Self::Usage(_) | Self::Input { .. } => ErrorKind::InvalidArgument,
            Self::Io { source, .. } | Self::Stdout(source) => classify_by_source(source),
        }
    }
}

/// The JSON error object's `kind`: the kind's name in `snake_case`.
pub(crate) use reef_client::error::kind_text;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_follow_the_readme_table() {
        let cases = [
            (ErrorKind::InvalidArgument, 2, "invalid_argument"),
            (ErrorKind::NotFound, 3, "not_found"),
            (ErrorKind::AlreadyExists, 4, "already_exists"),
            (ErrorKind::Conflict, 5, "conflict"),
            (ErrorKind::Unavailable, 6, "unavailable"),
            (ErrorKind::PermissionDenied, 7, "permission_denied"),
            (ErrorKind::Io, 8, "io"),
            (ErrorKind::Unsupported, 9, "unsupported"),
            (ErrorKind::Internal, 1, "internal"),
        ];
        for (kind, code, text) in cases {
            let error = CliError::Refused {
                kind,
                message: String::new(),
                advice: None,
            };
            assert_eq!(error.exit_code(), code, "{kind:?}");
            assert_eq!(kind_text(kind), text);
        }
        let not_running = CliError::NotRunning {
            socket: "/s".into(),
            start: Vec::new(),
            autostart_off: true,
        };
        assert_eq!(not_running.exit_code(), 6);
    }

    /// #188 test 1: a create's deadline error says the base build goes on.
    #[test]
    fn create_timeout_explains_the_base_cache() {
        let error = CliError::CreateTimeout {
            after: Duration::from_mins(5),
        };
        assert_eq!(error.kind(), ErrorKind::Unavailable);
        assert_eq!(error.exit_code(), 6);
        let message = error.to_string();
        assert!(message.contains("within 5m"), "{message}");
        assert!(message.contains("--timeout"), "{message}");
        assert!(message.contains("base checkout"), "{message}");
        let advice = error.advice().expect("advice");
        assert!(advice.hint.contains("base cache"), "{}", advice.hint);
        assert!(advice.hint.contains("--timeout"), "{}", advice.hint);
        assert!(advice.next.is_empty(), "{:?}", advice.next);
    }

    /// #188 test 2: every other deadline error keeps its message; its hint
    /// says a create that timed out keeps no workspace (#198).
    #[test]
    fn timeout_advice_says_a_create_keeps_nothing() {
        let error = CliError::Timeout {
            after: Duration::from_secs(30),
        };
        assert_eq!(
            error.to_string(),
            "the daemon did not answer within 30s (--timeout); it may still finish the request"
        );
        let advice = error.advice().expect("advice");
        assert_eq!(
            advice.hint,
            "Retry with a longer --timeout; the request may have finished anyway. A create that timed out keeps no workspace: the daemon undoes it, or releases it if it finished, so run it again."
        );
        assert!(advice.next.is_empty(), "{:?}", advice.next);
    }
}
