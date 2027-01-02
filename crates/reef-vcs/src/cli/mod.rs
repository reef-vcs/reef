//! The `reef` command line (R1.22): every command is a call to the daemon
//! through [`reef_client::Client`], the VCS commands (`status`, `log`,
//! `show`, `diff`, `describe`, `abandon`, `undo`, `op`, `file`, `ws
//! snapshot`; R2.27) and `reef mcp`'s tools ([`crate::mcp`], R2.13)
//! included, except `config show`,
//! `completions`, `guide`, `schema`, `init` when it registers nothing (`--check`,
//! `--print`, `--no-register`), `daemon run`, and `restore`, which is
//! offline (R1.18). Output follows [`out`]'s
//! rules and failures exit with their kind's code ([`error`]).
//!
//! The agent-facing contract (R1.26, ADR 0025) is kept here and in
//! [`out`]: never interactive, every known fix on the error, the guide on
//! `reef` alone, `reef here`, and names that are only ever added (aliases
//! and unique prefixes resolve; nothing is renamed).

mod advice;
pub(crate) mod ambient;
pub(crate) mod ask;
mod autostart;
mod backup;
mod cargo_target;
pub(crate) mod changes;
pub(crate) mod comment;
mod config;
pub(crate) mod conflict;
pub(crate) mod conflict_assign;
pub(crate) mod daemon;
mod declare_hook;
mod diff;
mod env;
mod error;
mod evidence;
mod executor;
pub(crate) mod explain;
mod file;
pub(crate) mod guide;
pub(crate) mod heartbeat;
mod helper;
mod here;
mod history;
pub(crate) mod holder;
mod hook;
mod identity;
pub(crate) mod inbox;
mod init;
mod input;
mod job;
pub(crate) mod land;
mod log;
mod op;
pub(crate) mod out;
pub(crate) mod policy;
mod presence;
pub(crate) mod proposal;
pub(crate) mod provenance;
mod provider;
pub(crate) mod publish;
mod qr;
mod rebase;
mod remote;
mod render;
mod render_vcs;
pub(crate) mod repo;
mod restore;
mod revert;
pub(crate) mod schema;
pub(crate) mod scope;
mod status;
mod store;
mod stream;
mod symbols;
mod ui;
mod verified;
mod ws;
mod ws_move;
mod ws_run;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{ArgAction, CommandFactory as _, FromArgMatches as _};
use reef_api::v1::{CreateWorkspaceRequest, CreateWorkspaceResponse, IfNotJj};
use reef_client::logging::EnvLog;
use reef_client::paths::{ClientConfig, PathOverrides};
use reef_client::{Client, ClientError};
use reef_error::{Advice, ErrorKind};

pub(crate) use error::CliError;
pub(crate) use out::{Out, Output, error_object};

/// The RPC deadline when `--timeout` is not given.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// `Repositories.Register`'s deadline when `--timeout` is not given:
/// initializing jj alongside git indexes every commit of the history, which
/// takes minutes on a large one.
pub(crate) const REGISTER_TIMEOUT: Duration = Duration::from_mins(10);
/// A workspace create's deadline when `--timeout` is not given: a create
/// that builds the base cache (the first in a repository, and on overlay or
/// copy each new tree) checks the whole tree out, which takes a minute or
/// more on a large one (#188).
pub(crate) const CREATE_TIMEOUT: Duration = Duration::from_mins(5);

/// A workspace create's deadline: `--timeout` as given, or
/// [`CREATE_TIMEOUT`].
pub(crate) fn create_deadline(timeout_flag: Option<Duration>) -> Duration {
    timeout_flag.unwrap_or(CREATE_TIMEOUT)
}

/// `reef --version`: the version, then the commit and target the binary was
/// built from (`build.rs`, R1.28), so a bug report names the exact binary.
const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("REEF_BUILD_COMMIT"),
    ", ",
    env!("REEF_BUILD_TARGET"),
    ")"
);

/// `reef`.
#[derive(Debug, clap::Parser)]
#[command(
    name = "reef",
    version = VERSION,
    propagate_version = true,
    infer_subcommands = true,
    about = "Reef: version control built for a world where AI agents write most of the code",
    after_help = "New here? `reef guide` explains Reef in one screen; `reef here` says where you are."
)]
pub(crate) struct Cli {
    #[command(flatten)]
    global: Global,
    /// None: print the guide (ADR 0025).
    #[command(subcommand)]
    command: Option<Command>,
}

/// `reef --help`, `-h` and `help`: the commands an agent needs first, then
/// every other command by name, in at most 512 bytes. Every live agent in
/// R2.17's benchmark ran `reef --help` first, and clap's 3.5 KB of it cost
/// more than the answer it was looking for (#122, ADR 0051).
const ROOT_HELP: &str = include_str!("help.txt");

/// The command line as `reef` parses it: the root's help is [`ROOT_HELP`],
/// and the global options but `-o` are hidden.
pub(crate) fn command() -> clap::Command {
    with_help_all(Cli::command()).help_template(ROOT_HELP)
}

/// The command line as `--help-all` prints it, and as completions and
/// `reef schema` describe it: clap's own help, every option shown.
pub(crate) fn command_all() -> clap::Command {
    with_help_all(Cli::command()).mut_args(|arg| arg.hide(false))
}

fn with_help_all(command: clap::Command) -> clap::Command {
    command.arg(
        clap::Arg::new("help_all")
            .long("help-all")
            .global(true)
            .action(ArgAction::HelpLong)
            .help("Print help with the options every command takes"),
    )
}

/// Parses a command line with [`command`], or with [`command_all`] when it
/// asks for `--help-all`.
fn parse(args: &[OsString]) -> Result<Cli, clap::Error> {
    let help_all = args
        .iter()
        .skip(1)
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--help-all");
    let mut command = if help_all { command_all() } else { command() };
    let matches = command.try_get_matches_from_mut(args)?;
    Cli::from_arg_matches(&matches).map_err(|error| error.format(&mut command))
}

/// Flags every command takes. All but `-o` are hidden from `--help` and
/// shown by `--help-all`: they repeated 1 KB in every command's help,
/// which an agent reads first (#122).
#[derive(Clone, Debug, clap::Args)]
pub(crate) struct Global {
    /// Output format: `brief` JSON when stdout is not a terminal, `text` when it is; `json` has every field.
    #[arg(
        short,
        long,
        global = true,
        value_enum,
        value_name = "FORMAT",
        env = OUTPUT_ENV
    )]
    output: Option<Output>,
    /// The daemon's state directory; overrides `REEF_STATE_DIR`.
    #[arg(long, global = true, value_name = "DIR", hide = true)]
    state_dir: Option<PathBuf>,
    /// The daemon's socket; overrides `REEF_SOCKET`.
    #[arg(long, global = true, value_name = "PATH", hide = true)]
    socket: Option<PathBuf>,
    /// The daemon's configuration file; overrides `REEF_CONFIG`.
    #[arg(long, global = true, value_name = "FILE", hide = true)]
    config: Option<PathBuf>,
    /// Fail instead of starting the daemon when it is not running.
    #[arg(long, global = true, hide = true)]
    no_autostart: bool,
    /// Fail instead of registering a repository that a path names (and
    /// initializing jj alongside git there) when it is not registered;
    /// overrides `[repo] auto_register`.
    #[arg(long, global = true, hide = true)]
    no_register: bool,
    /// How long to wait for the daemon's answer [default: 30s; 5m for a
    /// workspace create; 10m for registering a repository; 1h for `ws gc`;
    /// for `store build`, how long its command may run, 30m; for `evidence
    /// add --verified`, how long to wait for the approval, 2m].
    #[arg(long, global = true, value_name = "DURATION", value_parser = humantime::parse_duration, hide = true)]
    timeout: Option<Duration>,
    /// Print nothing on stderr but errors.
    #[arg(short, long, global = true, hide = true)]
    quiet: bool,
    /// Log the CLI's own debug events on stderr (`-vv` for trace).
    #[arg(short, long, global = true, action = ArgAction::Count, hide = true)]
    verbose: u8,
    /// The agent named on the operations this command causes; overrides `REEF_AGENT`.
    // `ws run` passes it on to its command as `REEF_AGENT` (R2.05).
    #[arg(long, global = true, value_name = "NAME", env = AGENT_ENV, hide_env = true, hide = true)]
    agent: Option<String>,
    /// Run on a daemon on another machine: a `reef remote add` name, or an https:// URL; overrides `REEF_REMOTE`.
    // Before the command, as `git -C` is: every command's long help is near
    // its 60-line budget (`help_fits_sixty_lines`).
    #[arg(
        long,
        value_name = "NAME",
        env = reef_client::remote::REMOTE_ENV,
        hide_env = true,
        hide = true,
        conflicts_with = "socket"
    )]
    remote: Option<String>,
}

impl Global {
    fn overrides(&self) -> PathOverrides {
        PathOverrides {
            state_dir: self.state_dir.clone(),
            socket: self.socket.clone(),
            config_file: self.config.clone(),
        }
    }

    fn load_config(&self) -> Result<ClientConfig, CliError> {
        ClientConfig::load(&self.overrides()).map_err(CliError::Config)
    }

    /// The client's state directory alone, for the remote profiles
    /// (R2.08): no socket is used, so none is checked.
    pub(crate) fn state_dir(&self) -> Result<PathBuf, CliError> {
        reef_client::paths::Layered::resolve(
            &self.overrides(),
            |name| std::env::var_os(name),
            reef_client::paths::platform_defaults,
        )
        .map(|layered| layered.state_dir)
        .map_err(CliError::Config)
    }

    /// The agent name, `--agent` else `REEF_AGENT`, checked and trimmed;
    /// `None` when neither names one.
    pub(crate) fn agent(&self) -> Result<Option<&str>, CliError> {
        let Some(agent) = &self.agent else {
            return Ok(None);
        };
        reef_client::check_agent(agent).map_err(CliError::Daemon)
    }

    /// `reef daemon start` with the flags that choose which daemon this
    /// command line talks to, so the advice starts that one.
    pub(crate) fn daemon_start(&self) -> Vec<String> {
        let mut argv = vec!["reef".to_owned()];
        for (flag, value) in [
            ("--state-dir", &self.state_dir),
            ("--socket", &self.socket),
            ("--config", &self.config),
        ] {
            if let Some(value) = value {
                argv.push(flag.to_owned());
                argv.push(value.display().to_string());
            }
        }
        argv.extend(["daemon".to_owned(), "start".to_owned()]);
        argv
    }

    /// `reef daemon stop` with the flags that choose which daemon this
    /// command line talks to.
    pub(crate) fn daemon_stop(&self) -> Vec<String> {
        let mut argv = self.daemon_start();
        argv.pop();
        argv.push("stop".to_owned());
        argv
    }
}

/// The default for `-o`, so a harness that gives its agent a terminal can
/// still have JSON everywhere.
const OUTPUT_ENV: &str = "REEF_OUTPUT";
/// The default for `--agent`, so a harness names each agent once (R2.05).
pub(crate) const AGENT_ENV: &str = "REEF_AGENT";

/// In the order `--help` lists them: the agent's path first.
#[derive(Debug, clap::Subcommand)]
enum Command {
    /// Create, list, inspect, and release workspaces.
    #[command(visible_alias = "workspace", infer_subcommands = true)]
    Ws(ws::Args),
    /// Show the workspace you are in, its lease, and what to do next.
    #[command(after_help = "Example: reef here -o json | jq .next")]
    Here(here::Args),
    /// Show what the workspace changes, after a snapshot, and the repository's state.
    Status(status::Args),
    /// List changes, newest first.
    #[command(after_help = "Example: reef log -r 'trunk()..@' --limit 20")]
    Log(log::Args),
    /// Show a change and the paths it changes.
    Show(changes::ShowArgs),
    /// Show the lines a change changes, or the difference between two revisions.
    #[command(
        after_help = "Example: reef diff --from 'trunk()' --stat   # or --symbols, or --expand Parser#parse"
    )]
    Diff(diff::Args),
    /// Set a change's description.
    #[command(after_help = "Example: reef describe -m 'fix the parser'")]
    Describe(changes::DescribeArgs),
    /// Abandon a change: its descendants move onto its parents.
    Abandon(changes::AbandonArgs),
    /// Bring a change, with the changes above it, onto the newest trunk.
    #[command(
        after_help = "Example: reef rebase   # fetches trunk first; --onto main@origin, --no-fetch"
    )]
    Rebase(rebase::RebaseArgs),
    /// Fetch trunk's branch, or others, from the repository's git remote.
    Fetch(rebase::FetchArgs),
    /// Make a change that takes landed commits out, proposed with --propose.
    #[command(
        after_help = "Example: reef revert <commit> --propose   # lands like any change: reef land"
    )]
    Revert(revert::RevertArgs),
    /// Push a change to a branch on the repository's git remote for review.
    #[command(
        after_help = "Example: reef publish -m 'fix the parser'   # its next opens the pull request"
    )]
    Publish(publish::PublishArgs),
    /// Propose a change for main: its lifecycle moves from draft to proposed.
    #[command(after_help = "Example: reef propose @- -m 'ready for review'")]
    Propose(proposal::ProposeArgs),
    /// List, show, withdraw, decline and supersede proposals.
    #[command(infer_subcommands = true)]
    Proposal(proposal::Args),
    /// Land a proposed change on its bookmark, if the policy there allows it.
    #[command(after_help = "Example: reef land @-   # --no-wait returns once it is queued")]
    Land(land::LandArgs),
    /// List and show landings, with what the policy decided.
    #[command(infer_subcommands = true)]
    Landing(land::Args),
    /// Notes on changes, and instructions for the session that made them.
    #[command(infer_subcommands = true)]
    Comment(comment::Args),
    /// Ask a person for help on a change: what is wrong, what you tried, your question.
    #[command(
        after_help = "Example: reef ask -m 'Which config format?' --tried 'read docs/config.md' --reason decision --wait 10m"
    )]
    Ask(ask::AskArgs),
    /// What needs you now, what you watch, and what landed since you last looked.
    #[command(after_help = "Example: reef inbox   # every repository; --repo to narrow it")]
    Inbox(inbox::InboxArgs),
    /// Revert one operation (`reef op log` lists them).
    Undo(op::UndoArgs),
    /// List the operation log, or show one operation.
    #[command(visible_alias = "operation", infer_subcommands = true)]
    Op(op::Args),
    /// Show which changes touched files or symbols, who wrote them, and what became of them.
    #[command(
        after_help = "Example: reef history src/parser.py --since 7d   # or --symbol Parser#parse --group-by agent"
    )]
    History(history::Args),
    /// Show why a file's lines exist, or which changes touched a symbol.
    #[command(
        after_help = "Example: reef explain src/parser.py --lines 40-52   # or --symbol Parser#parse --model example/model-x"
    )]
    Explain(explain::Args),
    /// Show what agents are doing now: activity, editing, leases, progress.
    #[command(infer_subcommands = true)]
    Presence(presence::Args),
    /// Open the web UI in a browser.
    #[command(after_help = "Example: reef ui --print")]
    Ui(ui::Args),
    /// Reach a daemon on another machine, and issue tokens for it.
    #[command(infer_subcommands = true)]
    Remote(remote::Args),
    /// Read files and list directories at any revision.
    #[command(infer_subcommands = true)]
    File(file::Args),
    /// Index and list symbols: definitions and references by file or name.
    #[command(visible_alias = "sym", infer_subcommands = true)]
    Symbols(symbols::Args),
    /// Add and list evidence: signed claims, such as test results, about a revision's tree.
    #[command(infer_subcommands = true)]
    Evidence(evidence::Args),
    /// Operator identities, and the session keys the daemon certifies for them.
    #[command(infer_subcommands = true)]
    Identity(identity::Args),
    /// Show who recorded each commit, in which session, under which declared model, task and instruction.
    #[command(infer_subcommands = true)]
    Provenance(provenance::Args),
    /// Ask executors to check a tree, and follow the jobs: the executor protocol's requester side.
    #[command(infer_subcommands = true)]
    Job(job::Args),
    /// Run checks for jobs: Reef's reference executor, each check in a sandbox, evidence signed.
    Executor(executor::Args),
    /// Check and evaluate the repository's policy: which evidence and sign-offs a change needs to land.
    #[command(infer_subcommands = true)]
    Policy(policy::Args),
    /// Show conflicts as data: each side, the commit it came from, and who wrote it.
    #[command(infer_subcommands = true)]
    Conflict(conflict::Args),
    /// Print the agent guide: what Reef is and the commands that matter.
    #[command(visible_alias = "agent-guide")]
    Guide(guide::Args),
    /// Set up a repository for coding agents: register it and write AGENTS.md and the like.
    #[command(after_help = "Example: reef init --check   # in CI: exit 3 if a file is stale")]
    Init(init::Args),
    /// Serve Reef's API to an agent harness over MCP on stdio (put it in the harness's config).
    #[command(
        after_help = "Example: reef mcp   # as the command of a stdio server in the harness's MCP config"
    )]
    Mcp,
    /// Print the commands, MCP tools and API as JSON Schema, to generate tool definitions.
    #[command(
        after_help = "Example: reef schema cli ws create   # or mcp, api, evidence; --descriptor-set"
    )]
    Schema(schema::Args),
    /// Register and forget repositories.
    #[command(infer_subcommands = true)]
    Repo(repo::Args),
    /// Build and list shared dependency stores.
    #[command(infer_subcommands = true)]
    Store(store::Args),
    /// Run, start, stop, or query the daemon.
    #[command(infer_subcommands = true)]
    Daemon(daemon::Args),
    /// Inspect the daemon's configuration.
    #[command(infer_subcommands = true)]
    Config(config::Args),
    /// Back up the daemon's state to a directory.
    Backup(backup::Args),
    /// Restore the daemon's state from a backup (offline).
    Restore(restore::Args),
    /// Print a shell completion script.
    Completions {
        /// The shell.
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
}

/// What a command that talks to the daemon gets.
#[derive(Clone)]
pub(crate) struct Ctx {
    pub(crate) client: Client,
    pub(crate) out: Out,
    pub(crate) timeout: Duration,
    /// `--timeout` as given, for a command whose default differs (`ws gc`).
    pub(crate) timeout_flag: Option<Duration>,
    /// Whether a command given a path in no registered repository registers
    /// it and retries (R1.25): `[repo] auto_register` and no
    /// `--no-register`.
    pub(crate) auto_register: bool,
    /// `--agent` or `REEF_AGENT`, which the client sends on every call and
    /// `ws run` passes on to its command.
    pub(crate) agent: Option<String>,
}

impl Ctx {
    /// Awaits `call` for at most the RPC deadline.
    pub(crate) async fn call<T>(
        &self,
        call: impl Future<Output = Result<T, ClientError>>,
    ) -> Result<T, CliError> {
        self.call_within(self.timeout, call).await
    }

    /// Awaits `call` for at most `deadline`, for a call known to take
    /// longer than most.
    // Not `async`: a second layer of future would hold `call` twice.
    pub(crate) fn call_within<T>(
        &self,
        deadline: Duration,
        call: impl Future<Output = Result<T, ClientError>>,
    ) -> impl Future<Output = Result<T, CliError>> {
        self.call_within_as(deadline, |after| CliError::Timeout { after }, call)
    }

    /// [`Ctx::call_within`], the deadline's error built by `timeout`: a
    /// create's says that a base checkout it started goes on (#188).
    pub(crate) async fn call_within_as<T>(
        &self,
        deadline: Duration,
        timeout: fn(Duration) -> CliError,
        call: impl Future<Output = Result<T, ClientError>>,
    ) -> Result<T, CliError> {
        match tokio::time::timeout(deadline, call).await {
            Ok(result) => result.map_err(CliError::Daemon),
            Err(_) => Err(timeout(deadline)),
        }
    }

    /// [`Ctx::call_with_repo_within`] with the RPC deadline.
    pub(crate) async fn call_with_repo<T, F, Fut>(
        &self,
        repo: &RepoArg,
        call: F,
    ) -> Result<T, CliError>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = Result<T, ClientError>>,
    {
        self.call_with_repo_within(self.timeout, repo, call).await
    }

    /// Awaits `call(repo)`, `repo` as the request's repository field, for at
    /// most `deadline`. If `repo` is a path in no registered repository,
    /// registers the repository containing it, initializing jj alongside a
    /// plain git checkout (R1.25), says so on stderr, and calls once more;
    /// a second failure is returned as it is. Not with `--no-register` or
    /// `[repo] auto_register = false`, and never for a repo id or prefix.
    // Not `async`, as `call_within` is not.
    pub(crate) fn call_with_repo_within<T, F, Fut>(
        &self,
        deadline: Duration,
        repo: &RepoArg,
        call: F,
    ) -> impl Future<Output = Result<T, CliError>>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = Result<T, ClientError>>,
    {
        self.call_with_repo_as(deadline, |after| CliError::Timeout { after }, repo, call)
    }

    /// `WorkspaceService.CreateWorkspace` with `request`, `repo` as its
    /// repository, as [`Ctx::call_with_repo_within`] calls it: within
    /// [`create_deadline`], and a deadline reached is
    /// [`CliError::CreateTimeout`] (#188). An implicit register keeps its
    /// own deadline and error.
    pub(crate) async fn create_with_repo(
        &self,
        repo: &RepoArg,
        request: CreateWorkspaceRequest,
    ) -> Result<CreateWorkspaceResponse, CliError> {
        self.call_with_repo_as(
            create_deadline(self.timeout_flag),
            |after| CliError::CreateTimeout { after },
            repo,
            |repo| {
                self.client.create_workspace(CreateWorkspaceRequest {
                    repo,
                    ..request.clone()
                })
            },
        )
        .await
    }

    /// [`Ctx::call_with_repo_within`], each attempt's deadline error built
    /// by `timeout`.
    async fn call_with_repo_as<T, F, Fut>(
        &self,
        deadline: Duration,
        timeout: fn(Duration) -> CliError,
        repo: &RepoArg,
        call: F,
    ) -> Result<T, CliError>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = Result<T, ClientError>>,
    {
        let result = self
            .call_within_as(deadline, timeout, call(repo.text()))
            .await;
        let RepoArg::Path(path) = repo else {
            return result;
        };
        match result {
            Err(error) if self.auto_register && is_unregistered_path(&error) => {
                self.register_implicitly(path).await?;
                self.call_within_as(deadline, timeout, call(repo.text()))
                    .await
            }
            result => result,
        }
    }

    /// `Repositories.Register` with `INIT_ALONGSIDE_GIT`, and the stderr
    /// line that says the checkout was changed.
    async fn register_implicitly(&self, path: &Path) -> Result<(), CliError> {
        let response = self
            .call_within(
                self.timeout_flag.unwrap_or(REGISTER_TIMEOUT),
                self.client
                    .register_repository(path, IfNotJj::InitAlongsideGit),
            )
            .await?;
        let root = response
            .repository
            .as_ref()
            .map(|repo| repo.root.clone())
            .ok_or_else(|| repo::missing("repository"))?;
        if response.initialized_jj {
            self.out.note(&format!(
                "reef: registered {root} and initialized jj alongside git"
            ));
        } else if !response.already_registered {
            // Already registered: another command did it meanwhile.
            self.out.note(&format!("reef: registered {root}"));
        }
        Ok(())
    }
}

/// Whether the daemon refused a request because no registered repository
/// contains the path it named: reason `REPOSITORY_NOT_REGISTERED` (R2.05).
/// Every v1 daemon sends it; a 0.1 daemon is restarted before this matters.
fn is_unregistered_path(error: &CliError) -> bool {
    matches!(
        error,
        CliError::Daemon(ClientError::Rpc { reason, .. })
            if reason == reef_api::error::REPOSITORY_NOT_REGISTERED
    )
}

/// Parses the command line, runs the command, and maps its failure to an
/// exit code. Never panics on a daemon error.
pub(crate) fn main() -> ExitCode {
    // Git's own arguments follow, so before any parsing (R4.14).
    if reef_client::git_guard::requested() {
        return reef_client::git_guard::run();
    }
    let args: Vec<OsString> = std::env::args_os().collect();
    let cli = match parse(&args) {
        Ok(cli) => cli,
        Err(error) => return usage_error(&error, &args),
    };
    let Cli { global, command } = cli;
    let Some(command) = command else {
        // `reef` alone: the guide, exit 0, never clap's usage error.
        let out = Out::detect(global.output.or(Some(Output::Text)), global.quiet);
        return match guide::print(&out, &guide::Args::default()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                out.error(&error);
                ExitCode::from(error.exit_code())
            }
        };
    };
    // Before logging and the runtime: the daemon binary replaces this
    // process, and must start before it has any other thread.
    if let Command::Daemon(daemon::Args {
        command: daemon::DaemonCommand::Run { serve_remote },
    }) = &command
    {
        let out = Out::detect(global.output, global.quiet);
        if global.remote.is_some() {
            let error = local_only_error("daemon");
            out.error(&error);
            return ExitCode::from(error.exit_code());
        }
        return daemon::run_foreground(&global, &out, *serve_remote);
    }
    // `config show` prints TOML unless asked for JSON; see its module. `ws
    // run`'s stdout is its command's, so it prints JSON only when asked. The
    // guide is prose for a model to read; JSON escapes would cost it tokens.
    let flag = match &command {
        // Stdout is the protocol's; the server writes only notes, to stderr.
        Command::Mcp => Some(Output::Text),
        Command::Config(_) | Command::Guide(_) => global.output.or(Some(Output::Text)),
        Command::Ws(args) if args.is_run() => global.output.or(Some(Output::Text)),
        Command::Init(args) if args.prints_text() => global.output.or(Some(Output::Text)),
        // `file read`'s bytes are its machine-readable form (R2.27).
        Command::File(args) if args.is_read() => global.output.or(Some(Output::Text)),
        // So are `evidence artifact read`'s (R3.02).
        Command::Evidence(args) if args.is_artifact_read() => global.output.or(Some(Output::Text)),
        _ => global.output,
    };
    let out = Out::detect(flag, global.quiet);
    // A harness's hook never fails and prints nothing: one whose logging
    // cannot start (a bad `REEF_LOG` in the harness) runs without it.
    let hook = match &command {
        Command::Presence(args) => args.is_hook(),
        Command::Provenance(args) => args.is_hook(),
        Command::Comment(args) => comment::is_hook(args).is_some(),
        _ => false,
    };
    if let Err(error) = init_logging(global.verbose)
        && !hook
    {
        out.error(&error);
        return ExitCode::from(error.exit_code());
    }
    tracing::debug!(target: "reef", version = env!("CARGO_PKG_VERSION"), "starting");
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(source) => {
            let error = CliError::Runtime(source);
            out.error(&error);
            return ExitCode::from(error.exit_code());
        }
    };
    // `mcp` reruns nothing itself (it retries per call), and tokio's stdin
    // reader is a blocking thread that would hold up the runtime's drop.
    let rerunnable = !matches!(command, Command::Daemon(_) | Command::Mcp);
    let background = matches!(command, Command::Mcp);
    let result = match runtime.block_on(run(global.clone(), command, &out)) {
        // Only while no call has succeeded: one that did may have changed
        // something, which the rerun would repeat.
        // A remote daemon of another version is never restarted (R2.08).
        Err(CliError::Daemon(error @ ClientError::Incompatible { .. }))
            if global.remote.is_some() =>
        {
            Err(remote_version_mismatch(error))
        }
        Err(CliError::Daemon(error @ ClientError::Incompatible { .. }))
            if rerunnable && !reef_client::any_call_answered() =>
        {
            runtime.block_on(rerun(&global, &out, error, &args))
        }
        Err(CliError::Daemon(error @ ClientError::Incompatible { .. })) => {
            Err(old_daemon(&global, error))
        }
        result => result,
    };
    if background {
        runtime.shutdown_background();
    }
    let code = match result {
        Ok(code) => code,
        Err(error) => {
            out.error(&error);
            ExitCode::from(error.exit_code())
        }
    };
    out.note_git_id();
    code
}

/// The running daemon could not serve the command (`incompatible`, a
/// [`ClientError::Incompatible`]): restart it if it is idle and run the
/// command once more, from the same arguments (R2.01). Called only when no
/// call of the command had succeeded, so the failed one, which changed
/// nothing, was its first and the rerun repeats nothing.
async fn rerun(
    global: &Global,
    out: &Out,
    incompatible: ClientError,
    args: &[OsString],
) -> Result<ExitCode, CliError> {
    daemon::restart(global, out, incompatible).await?;
    let Cli { global, command } =
        parse(args).map_err(|error| CliError::Usage(error.to_string()))?;
    let Some(command) = command else {
        return Ok(ExitCode::SUCCESS);
    };
    match Box::pin(run(global.clone(), command, out)).await {
        Err(CliError::Daemon(error @ ClientError::Incompatible { .. })) => {
            Err(old_daemon(&global, error))
        }
        result => result,
    }
}

/// A remote daemon that cannot serve this reef's call: it is another
/// version, and one side must be upgraded (R2.08).
fn remote_version_mismatch(error: ClientError) -> CliError {
    CliError::Advised {
        advice: Advice::hint(
            "The remote daemon is another version of reef than this one: upgrade reef on one side (`reef --remote … daemon status` shows its version).",
        ),
        error: Box::new(error),
    }
}

/// A daemon that cannot serve this reef and is not restarted, with the
/// `reef daemon stop` that lets the next command start the matching one.
pub(crate) fn old_daemon(global: &Global, error: ClientError) -> CliError {
    let active_workspaces = match &error {
        ClientError::Incompatible {
            active_workspaces, ..
        } => *active_workspaces,
        _ => 0,
    };
    CliError::OldDaemon {
        stop: global.daemon_stop(),
        active_workspaces,
        error: Box::new(error),
    }
}

/// The CLI's filter when neither `REEF_LOG` nor `RUST_LOG` is set and no
/// `-v` is given: the CLI's own `info` events are not for the person at the
/// terminal. `reef-daemon` sets up its own logging.
const CLI_DEFAULT_FILTER: &str = "warn";

fn init_logging(verbose: u8) -> Result<(), CliError> {
    let env = EnvLog::from_env().map_err(CliError::Logging)?;
    let filter = match verbose {
        0 => env.filter.unwrap_or_else(|| CLI_DEFAULT_FILTER.to_owned()),
        1 => "debug".to_owned(),
        _ => "trace".to_owned(),
    };
    reef_client::logging::init(&filter, env.format).map_err(CliError::Logging)
}

/// The command a remote daemon cannot run, by name: it needs this
/// machine's directories or processes, or calls an ADMIN RPC, which the
/// remote listener never serves (R2.08).
fn local_only(command: &Command) -> Option<&'static str> {
    Some(match command {
        Command::Here(_) => "here",
        Command::Ws(args) if args.is_run() => "ws run",
        Command::Ws(args) if args.is_gc() => "ws gc",
        Command::Ws(args) if args.is_provider() => "ws provider",
        Command::Ws(args) if args.is_follow() => "ws renew --follow",
        Command::Ui(_) => "ui",
        Command::Init(_) => "init",
        Command::Mcp => "mcp",
        Command::Daemon(args) if !args.is_status() => "daemon",
        Command::Config(_) => "config",
        Command::Backup(_) => "backup",
        Command::Restore(_) => "restore",
        Command::Store(args) if args.is_build() => "store build",
        Command::Repo(args) if args.is_admin() => "repo register, forget and migrate",
        Command::Identity(args) if args.is_admin() => {
            "identity create, revoke, session revoke and authority rotate"
        }
        Command::Remote(args) => return args.local_only(),
        _ => return None,
    })
}

/// What a remote daemon cannot run instead, and why.
fn local_only_error(name: &str) -> CliError {
    let hint = match name {
        "here" => {
            "`reef here` reads this machine's directory: name the workspace with --workspace, or run `reef here` on the daemon's machine."
        }
        "ws run" => {
            "`ws run` runs a command in a directory on the daemon's machine: run it there, or use `reef --remote … ws create` and edit files with the API."
        }
        "ui" => "Open the web URL that `reef remote token create` printed on the daemon's machine.",
        _ => {
            "Run it on the daemon's machine; the remote listener serves the API to tokens, not its administration."
        }
    };
    CliError::Refused {
        kind: ErrorKind::Unsupported,
        message: format!("`reef {name}` does not run on a remote daemon (--remote)"),
        advice: Some(Advice::hint(hint)),
    }
}

async fn run(global: Global, command: Command, out: &Out) -> Result<ExitCode, CliError> {
    if global.remote.is_some()
        && let Some(name) = local_only(&command)
    {
        return Err(local_only_error(name));
    }
    if let Command::Executor(args) = &command
        && let Some(code) = args.probe()
    {
        return Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)));
    }
    let done = match command {
        Command::Guide(args) => guide::print(out, &args),
        Command::Here(args) => here::run(&connect(&global, out).await?, &global, args).await,
        Command::Status(args) => Box::pin(status::run(&connect(&global, out).await?, args)).await,
        Command::Log(args) => log::run(&connect(&global, out).await?, args).await,
        Command::Show(args) => Box::pin(changes::show(&connect(&global, out).await?, args)).await,
        Command::Diff(args) => Box::pin(diff::run(&connect(&global, out).await?, args)).await,
        Command::Describe(args) => {
            Box::pin(changes::describe(&connect(&global, out).await?, args)).await
        }
        Command::Publish(args) => {
            Box::pin(publish::publish(&connect(&global, out).await?, args)).await
        }
        Command::Rebase(args) => {
            Box::pin(rebase::rebase(&connect(&global, out).await?, args)).await
        }
        Command::Fetch(args) => Box::pin(rebase::fetch(&connect(&global, out).await?, args)).await,
        Command::Revert(args) => {
            Box::pin(revert::revert(&connect(&global, out).await?, args)).await
        }
        Command::Abandon(args) => changes::abandon(&connect(&global, out).await?, args).await,
        Command::Propose(args) => {
            Box::pin(proposal::propose(&connect(&global, out).await?, args)).await
        }
        Command::Land(args) => Box::pin(land::land(&connect(&global, out).await?, args)).await,
        Command::Landing(args) => Box::pin(land::run(&connect(&global, out).await?, args)).await,
        Command::Proposal(args) => {
            Box::pin(proposal::run(&connect(&global, out).await?, args)).await
        }
        Command::Comment(args) if comment::is_hook(&args).is_some() => {
            match comment::is_hook(&args) {
                Some(next) => Box::pin(comment::run_hook(&global, next)).await,
                None => Ok(()),
            }
        }
        Command::Comment(args) => Box::pin(comment::run(&connect(&global, out).await?, args)).await,
        Command::Ask(args) => Box::pin(ask::run(&connect(&global, out).await?, args)).await,
        Command::Inbox(args) => Box::pin(inbox::run(&connect(&global, out).await?, args)).await,
        Command::Undo(args) => op::undo(&connect(&global, out).await?, args).await,
        Command::Op(args) => op::run(&connect(&global, out).await?, args).await,
        Command::History(args) => history::run(&connect(&global, out).await?, args).await,
        Command::Explain(args) => Box::pin(explain::run(&connect(&global, out).await?, args)).await,
        Command::Presence(args) if args.is_hook() => match args.into_hook() {
            Some(hook) => Box::pin(hook::run(&global, hook)).await,
            None => Ok(()),
        },
        Command::Presence(args) => {
            Box::pin(presence::run(&connect(&global, out).await?, args)).await
        }
        Command::Ui(args) => ui::run(&connect(&global, out).await?, args).await,
        Command::Remote(args) => remote::run(&global, out, args).await,
        Command::File(args) => Box::pin(file::run(&connect(&global, out).await?, args)).await,
        Command::Symbols(args) => symbols::run(&connect(&global, out).await?, args).await,
        Command::Evidence(args) if args.is_offline() => args.run_offline(out),
        Command::Evidence(args) => Box::pin(evidence::run(&global, out, args)).await,
        Command::Identity(args) => identity::run(&connect(&global, out).await?, args).await,
        Command::Provenance(args) if args.is_hook() => match args.into_hook() {
            Some(hook) => declare_hook::run(&global, hook).await,
            None => Ok(()),
        },
        Command::Provenance(args) => provenance::run(&connect(&global, out).await?, args).await,
        Command::Job(args) => job::run(&connect(&global, out).await?, args).await,
        Command::Executor(args) => Box::pin(executor::run(&global, out, args)).await,
        Command::Policy(args) if args.is_offline() => args.run_offline(out),
        Command::Policy(args) => policy::run(&connect(&global, out).await?, args).await,
        Command::Conflict(args) => {
            Box::pin(conflict::run(&connect(&global, out).await?, &global, args)).await
        }
        Command::Init(args) => init::run(&global, out, args).await,
        Command::Mcp => return crate::mcp::serve(global, out).await,
        Command::Schema(args) => schema::run(out, &args),
        Command::Daemon(args) => daemon::run(&global, out, args).await,
        Command::Config(args) => args.run(&global, out),
        Command::Completions { shell } => {
            let mut command = command_all();
            let mut buffer = Vec::new();
            clap_complete::generate(shell, &mut command, "reef", &mut buffer);
            out.raw(&buffer)
        }
        Command::Repo(args) => repo::run(&connect(&global, out).await?, args).await,
        Command::Ws(args) => {
            return Box::pin(ws::run(&connect(&global, out).await?, &global, args)).await;
        }
        Command::Store(args) => return store::run(&connect(&global, out).await?, args).await,
        Command::Backup(args) => return backup::run(&global, out, args).await,
        Command::Restore(args) => restore::run(&global, out, &args),
    };
    done.map(|()| ExitCode::SUCCESS)
}

/// Connects to the daemon, starting it first when nothing answers on its
/// socket, unless `--no-autostart`.
pub(crate) async fn connect(global: &Global, out: &Out) -> Result<Ctx, CliError> {
    connect_with(global, out, None).await
}

/// [`connect`], with `token` in place of `REEF_REMOTE_TOKEN` for a remote
/// daemon (`reef executor run --token-file`).
pub(crate) async fn connect_with(
    global: &Global,
    out: &Out,
    token: Option<reef_client::remote::Token>,
) -> Result<Ctx, CliError> {
    // Before the socket is tried, so a bad name starts no daemon.
    let agent = global.agent()?.map(str::to_owned);
    if let Some(chosen) = &global.remote {
        let target = remote::target_with(global, chosen, token)?;
        let client = Client::connect_remote(&target)
            .await
            .map_err(CliError::Daemon)?;
        let client = match &agent {
            Some(agent) => client.with_agent(agent).map_err(CliError::Daemon)?,
            None => client,
        };
        REMOTE_MODE.store(true, std::sync::atomic::Ordering::Relaxed);
        return Ok(Ctx {
            client: client.noting_git_ids(out.git_id_mark()),
            out: out.clone(),
            timeout: global.timeout.unwrap_or(DEFAULT_TIMEOUT),
            timeout_flag: global.timeout,
            // A path names the daemon's machine; nothing is registered.
            auto_register: false,
            agent,
        });
    }
    let config = global.load_config()?;
    let socket = &config.socket;
    let client = match Client::connect(socket).await {
        Ok(client) => client,
        Err(ClientError::Connect { .. }) if !global.no_autostart => {
            let started = autostart::start(global, out, &config).await?;
            if started.spawned {
                out.note(&format!("reef: started daemon (pid {})", started.pid));
            }
            started.client
        }
        Err(ClientError::Connect { .. }) => {
            return Err(CliError::NotRunning {
                socket: socket.clone(),
                start: global.daemon_start(),
                autostart_off: true,
            });
        }
        Err(error) => return Err(CliError::Daemon(error)),
    };
    let client = match &agent {
        Some(agent) => client.with_agent(agent).map_err(CliError::Daemon)?,
        None => client,
    };
    Ok(Ctx {
        client: client.noting_git_ids(out.git_id_mark()),
        out: out.clone(),
        timeout: global.timeout.unwrap_or(DEFAULT_TIMEOUT),
        timeout_flag: global.timeout,
        auto_register: config.auto_register && !global.no_register,
        agent,
    })
}

/// Set once a command connects to a remote daemon (R2.08): paths on the
/// command line name the daemon's machine, so they are sent as given, and
/// nothing is resolved against this machine's current directory.
static REMOTE_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether this command talks to a remote daemon.
pub(crate) fn remote_mode() -> bool {
    REMOTE_MODE.load(std::sync::atomic::Ordering::Relaxed)
}

/// The output mode a command line asks for, read from the raw arguments
/// for when clap could not parse them, else from `REEF_OUTPUT`.
fn output_mode(args: &[OsString]) -> Option<Output> {
    output_flag(args).or_else(|| {
        let value = std::env::var(OUTPUT_ENV).ok()?;
        <Output as clap::ValueEnum>::from_str(&value, false).ok()
    })
}

/// The output mode the raw arguments ask for with `-o`.
fn output_flag(args: &[OsString]) -> Option<Output> {
    let parse = |value: &str| match value {
        "json" => Some(Output::Json),
        "brief" => Some(Output::Brief),
        "text" | "toml" => Some(Output::Text),
        _ => None,
    };
    let mut found = None;
    let mut iter = args.iter().skip(1).filter_map(|arg| arg.to_str());
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        let value = if arg == "-o" || arg == "--output" {
            iter.next()
        } else if let Some(value) = arg.strip_prefix("--output=") {
            Some(value)
        } else if let Some(value) = arg.strip_prefix("-o") {
            Some(value.strip_prefix('=').unwrap_or(value))
        } else {
            None
        };
        if let Some(mode) = value.and_then(parse) {
            found = Some(mode);
        }
    }
    found
}

/// Commands an agent guesses when it wants to know where it is, which
/// Reef does not have: every agent in RX.07's scenario D tried `reef
/// status` before `reef here`, and `status` became a command in R2.27. A
/// hint, never an alias (ADR 0025). Unique prefixes of real commands never
/// get here.
const ORIENTATION_GUESSES: &[&str] = &["info", "where", "whereami", "whoami"];

/// Top-level commands an agent with git or jj habits types to catch up with
/// trunk (#259): each is a usage error whose `next` is `reef rebase`, never
/// an alias (ADR 0025). #261 folds these into its table of git verbs.
const REBASE_GUESSES: &[&str] = &["pull", "sync", "merge"];

/// clap could not parse the command line: help and version print as clap
/// prints them; anything else is a usage error, exit 2, with the JSON error
/// object on stdout in JSON mode, its hint the usage line, or `reef here`
/// for a top-level orientation guess.
fn usage_error(error: &clap::Error, args: &[OsString]) -> ExitCode {
    use clap::error::ErrorKind as Clap;
    if matches!(error.kind(), Clap::DisplayHelp | Clap::DisplayVersion) {
        // A closed stdout is not worth reporting.
        let _ = error.print();
        return ExitCode::SUCCESS;
    }
    let out = Out::detect(output_mode(args), false);
    let rendered = error.render().to_string();
    let usage = usage_line(&rendered);
    let message = match error.kind() {
        // clap renders the command's help, whose first line is its `about`.
        Clap::DisplayHelpOnMissingArgumentOrSubcommand | Clap::MissingSubcommand => {
            "a subcommand is required; see --help".to_owned()
        }
        _ => rendered
            .lines()
            .next()
            .unwrap_or_default()
            .trim_start_matches("error: ")
            .to_owned(),
    };
    let fix = orientation_guess(error, usage)
        .map(|guess| {
            Advice::run(
                format!(
                    "Reef has no `{guess}`; `reef here` shows the workspace you are in and its change."
                ),
                here_argv(args),
            )
        })
        .or_else(|| {
            top_level_guess(error, usage, REBASE_GUESSES).map(|guess| {
                let why = if guess == "merge" {
                    " Reef rebases rather than merges:"
                } else {
                    ""
                };
                Advice::run(
                    format!(
                        "Reef has no `{guess}`.{why} `reef rebase` fetches trunk and brings the workspace's change onto it, files and all."
                    ),
                    daemon_argv(args, &["rebase"]),
                )
            })
        })
        .or_else(|| {
            onto_guess(error, args).map(|_| {
                Advice::run(
                    "`-o` is the output format here (json, text, brief); the destination is `--onto`.",
                    onto_argv(args),
                )
            })
        });
    out.usage_error(&rendered, &message, usage, fix.as_ref());
    ExitCode::from(ErrorKind::InvalidArgument.exit_code())
}

/// The usage line of clap's rendering of an error.
fn usage_line(rendered: &str) -> Option<&str> {
    rendered
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("Usage: "))
}

/// `reef here` with the raw arguments' `--state-dir`, `--socket`, and
/// `--config`, for when clap could not parse them: it asks the daemon the
/// command line addressed, as [`Global::daemon_start`] does.
fn here_argv(args: &[OsString]) -> Vec<String> {
    daemon_argv(args, &["here"])
}

/// `reef` with the raw arguments' `--state-dir`, `--socket`, and
/// `--config`, then `rest`: a command line that asks the daemon the failed
/// one addressed.
fn daemon_argv(args: &[OsString], rest: &[&str]) -> Vec<String> {
    const FLAGS: [&str; 3] = ["--state-dir", "--socket", "--config"];
    let mut next = vec!["reef".to_owned()];
    let mut iter = args.iter().skip(1).filter_map(|arg| arg.to_str());
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        for flag in FLAGS {
            let value = if arg == flag {
                iter.next()
            } else {
                arg.strip_prefix(flag)
                    .and_then(|rest| rest.strip_prefix('='))
            };
            if let Some(value) = value {
                next.extend([flag.to_owned(), value.to_owned()]);
            }
        }
    }
    next.extend(rest.iter().map(|word| (*word).to_owned()));
    next
}

/// The unknown command, if clap rejected one of `guesses` in `reef`'s own
/// position.
fn top_level_guess<'a>(
    error: &'a clap::Error,
    usage: Option<&str>,
    guesses: &[&str],
) -> Option<&'a str> {
    use clap::error::{ContextKind, ContextValue, ErrorKind as Clap};
    if error.kind() != Clap::InvalidSubcommand {
        return None;
    }
    let Some(ContextValue::String(name)) = error.get(ContextKind::InvalidSubcommand) else {
        return None;
    };
    let root = command().render_usage().to_string();
    (guesses.contains(&name.as_str()) && usage == Some(root.trim())).then_some(name.as_str())
}

/// The value given to `-o`/`--output` on `reef rebase`, when it is not an
/// output format: jj's `-o` is `--onto` (#259).
fn onto_guess(error: &clap::Error, args: &[OsString]) -> Option<String> {
    use clap::error::{ContextKind, ContextValue, ErrorKind as Clap};
    if error.kind() != Clap::InvalidValue {
        return None;
    }
    let Some(ContextValue::String(arg)) = error.get(ContextKind::InvalidArg) else {
        return None;
    };
    if !arg.starts_with("--output") && !arg.starts_with("-o") {
        return None;
    }
    if !args.iter().any(|word| word.to_str() == Some("rebase")) {
        return None;
    }
    match error.get(ContextKind::InvalidValue) {
        Some(ContextValue::String(value)) if !value.is_empty() => Some(value.clone()),
        _ => None,
    }
}

/// The command line with `-o X` (`-oX`, `--output X`, `--output=X`) as
/// `--onto X`, everything else kept: `reef rebase -o main`'s fix.
fn onto_argv(args: &[OsString]) -> Vec<String> {
    let mut next = vec!["reef".to_owned()];
    let mut words = args.iter().skip(1).filter_map(|arg| arg.to_str());
    while let Some(word) = words.next() {
        if word == "-o" || word == "--output" {
            next.push("--onto".to_owned());
            if let Some(value) = words.next() {
                next.push(value.to_owned());
            }
        } else if let Some(value) = word
            .strip_prefix("--output=")
            .or_else(|| word.strip_prefix("-o").filter(|rest| !rest.is_empty()))
        {
            next.extend(["--onto".to_owned(), value.to_owned()]);
        } else {
            next.push(word.to_owned());
        }
    }
    next
}

/// The unknown command, if clap rejected one of [`ORIENTATION_GUESSES`]
/// in `reef`'s own position (`reef status`, not `reef ws status`): the
/// usage line clap rendered is the root command's.
fn orientation_guess<'a>(error: &'a clap::Error, usage: Option<&str>) -> Option<&'a str> {
    use clap::error::{ContextKind, ContextValue, ErrorKind as Clap};
    if error.kind() != Clap::InvalidSubcommand {
        return None;
    }
    let Some(ContextValue::String(name)) = error.get(ContextKind::InvalidSubcommand) else {
        return None;
    };
    let root = command().render_usage().to_string();
    (ORIENTATION_GUESSES.contains(&name.as_str()) && usage == Some(root.trim()))
        .then_some(name.as_str())
}

/// A repository as a command line names it (`--repo`, `repo forget`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RepoArg {
    /// A file or directory that exists, made absolute: what implicit
    /// registration may register (R1.25).
    Path(PathBuf),
    /// Anything else, as the request's repository field: an id or id prefix
    /// (4 to 16 hex characters) as given, or a path that does not exist made
    /// absolute. Never registered.
    Named(String),
}

impl RepoArg {
    /// `text` as a path if it exists on disk, else as an id or prefix if it
    /// looks like one, else as a path that does not exist. An existing
    /// directory whose name is hex is a path.
    pub(crate) fn parse(text: &str) -> Result<RepoArg, CliError> {
        if remote_mode() {
            return Ok(RepoArg::Named(text.to_owned()));
        }
        let path = Path::new(text);
        if !text.is_empty() && path.exists() {
            return absolute(path).map(RepoArg::Path);
        }
        let is_prefix =
            (4..=16).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit());
        if is_prefix {
            return Ok(RepoArg::Named(text.to_owned()));
        }
        absolute(path).map(|path| RepoArg::Named(path.display().to_string()))
    }

    /// The current directory: the default repository of commands with
    /// `--repo`.
    pub(crate) fn current() -> Result<RepoArg, CliError> {
        // This machine's directory names nothing on a remote daemon (R2.08).
        if remote_mode() {
            return Err(scope::scope_required());
        }
        current_dir().map(RepoArg::Path)
    }

    /// The text of the request's repository field.
    pub(crate) fn text(&self) -> String {
        match self {
            RepoArg::Path(path) => path.display().to_string(),
            RepoArg::Named(text) => text.clone(),
        }
    }
}

/// The current directory.
fn current_dir() -> Result<PathBuf, CliError> {
    std::env::current_dir().map_err(|source| CliError::Io {
        op: "read the current directory",
        path: PathBuf::from("."),
        source,
    })
}

/// `path` made absolute against the current directory.
pub(crate) fn absolute(path: &Path) -> Result<PathBuf, CliError> {
    std::path::absolute(path).map_err(|source| CliError::Io {
        op: "resolve",
        path: path.to_owned(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    /// #188 test 3: a create waits 5 minutes, and `--timeout` replaces
    /// that either way.
    #[test]
    fn create_deadline_defaults_to_five_minutes() {
        assert_eq!(create_deadline(None), Duration::from_secs(300));
        assert_eq!(create_deadline(None), CREATE_TIMEOUT);
        assert_eq!(
            create_deadline(Some(Duration::from_secs(10))),
            Duration::from_secs(10)
        );
        assert_eq!(
            create_deadline(Some(Duration::from_mins(20))),
            Duration::from_mins(20)
        );
        assert!(CREATE_TIMEOUT > DEFAULT_TIMEOUT);
    }

    #[test]
    fn the_command_is_well_formed() {
        command().debug_assert();
        command_all().debug_assert();
    }

    /// Help written for a model (ADR 0025): one line of `about`, at most
    /// five of `long_about` at 100 columns (clap joins a paragraph's lines).
    #[test]
    fn help_text_is_short() {
        fn check(command: &clap::Command, path: &str, long: &mut Vec<String>) {
            if let Some(about) = command.get_about() {
                let about = about.to_string();
                if about.contains('\n') || about.len() > 100 {
                    long.push(format!("{path}: about: {about}"));
                }
            }
            if let Some(text) = command.get_long_about() {
                let lines: usize = text
                    .to_string()
                    .lines()
                    .map(|line| line.len().div_ceil(100).max(1))
                    .sum();
                if lines > 5 {
                    long.push(format!("{path}: long_about is {lines} lines"));
                }
            }
            for child in command.get_subcommands() {
                check(child, &format!("{path} {}", child.get_name()), long);
            }
        }
        let mut long = Vec::new();
        check(&Cli::command(), "reef", &mut long);
        assert!(long.is_empty(), "{long:#?}");
    }

    #[test]
    fn output_flag_reads_every_spelling() {
        for line in [
            &["reef", "-o", "json", "ws"][..],
            &["reef", "ws", "--output", "json"],
            &["reef", "--output=json"],
            &["reef", "-ojson"],
            &["reef", "-o=json"],
        ] {
            assert_eq!(output_flag(&args(line)), Some(Output::Json), "{line:?}");
        }
        assert_eq!(
            output_flag(&args(&["reef", "-o", "text"])),
            Some(Output::Text)
        );
        for line in [
            &["reef", "-o", "brief", "ws"][..],
            &["reef", "ws", "--output", "brief"],
            &["reef", "--output=brief"],
            &["reef", "-obrief"],
        ] {
            assert_eq!(output_flag(&args(line)), Some(Output::Brief), "{line:?}");
        }
        assert_eq!(output_flag(&args(&["reef", "ws", "list"])), None);
        assert_eq!(output_flag(&args(&["reef", "--", "-o", "json"])), None);
    }

    #[test]
    fn orientation_guesses_at_the_root_only() {
        let guess = |list: &[&str]| {
            let error = parse(&args(list)).unwrap_err();
            let rendered = error.render().to_string();
            orientation_guess(&error, usage_line(&rendered)).map(str::to_owned)
        };
        for word in ORIENTATION_GUESSES {
            assert_eq!(guess(&["reef", word]).as_deref(), Some(*word));
        }
        assert_eq!(
            guess(&["reef", "-o", "json", "--state-dir", "/x", "whoami"]).as_deref(),
            Some("whoami")
        );
        assert_eq!(guess(&["reef", "ws", "info"]), None);
        assert_eq!(guess(&["reef", "frobnicate"]), None);
        assert_eq!(guess(&["reef", "ws", "create", "--change"]), None);
        // `status` is a command (R2.27), so `st` is no longer `store`'s
        // unique prefix; `sto` is.
        assert!(parse(&args(&["reef", "status"])).is_ok());
        assert!(parse(&args(&["reef", "sto", "ls"])).is_ok());
        assert!(parse(&args(&["reef", "st", "ls"])).is_err());
    }

    #[test]
    fn here_keeps_the_daemon_the_command_line_named() {
        assert_eq!(
            here_argv(&args(&["reef", "-o", "json", "status"])),
            ["reef", "here"]
        );
        assert_eq!(
            here_argv(&args(&[
                "reef",
                "--socket",
                "/s.sock",
                "--state-dir=/st",
                "-q",
                "--config",
                "/c.toml",
                "status",
            ])),
            [
                "reef",
                "--socket",
                "/s.sock",
                "--state-dir",
                "/st",
                "--config",
                "/c.toml",
                "here"
            ]
        );
        assert_eq!(
            here_argv(&args(&["reef", "--", "status", "--socket", "/s"])),
            ["reef", "here"]
        );
    }

    #[test]
    fn repo_args_are_prefixes_or_absolute_paths() {
        let named = |text: &str| RepoArg::Named(text.to_owned());
        assert_eq!(RepoArg::parse("CAFE").unwrap(), named("CAFE"));
        assert_eq!(
            RepoArg::parse("0123456789abcdef").unwrap(),
            named("0123456789abcdef")
        );
        for path in ["./cafe", "abc", "cafe0123456789abc"] {
            let RepoArg::Named(text) = RepoArg::parse(path).unwrap() else {
                panic!("{path} does not exist, so it is not a path to register");
            };
            assert!(Path::new(&text).is_absolute(), "{path}");
        }
        assert_eq!(
            RepoArg::parse("/nonexistent/x").unwrap(),
            named("/nonexistent/x")
        );
        assert_eq!(
            RepoArg::parse(".").unwrap(),
            RepoArg::Path(std::env::current_dir().unwrap())
        );
        // An existing directory is a path even when its name is hex.
        let dir = tempfile::tempdir().unwrap();
        let hex = dir.path().join("cafe");
        std::fs::create_dir(&hex).unwrap();
        assert_eq!(
            RepoArg::parse(hex.to_str().unwrap()).unwrap(),
            RepoArg::Path(hex.clone())
        );
    }
}
