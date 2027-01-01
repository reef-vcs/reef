//! `reef-store`: the store server and its operator commands.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use clap::{Parser, Subcommand, ValueEnum};
use reef_api::store::auth::Scope;
use reef_client::logging::{self, EnvLog};
use reef_store::bucket::S3Bucket;
use reef_store::clock::SystemClock;
use reef_store::config::Config;
use reef_store::{
    Seams, Server, StartError, TokenInfo, create_token, health, init, list_tokens, migrate, pin,
    revoke_token, rewrap_keys, rotate_key,
};
use tokio::signal::unix::{SignalKind, signal};

/// The Reef store server.
#[derive(Parser)]
#[command(name = "reef-store", version)]
struct Cli {
    /// The configuration file.
    #[arg(long, env = "REEF_STORE_CONFIG", global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the store's API until SIGTERM.
    Serve,
    /// Bring the database's schema up to date.
    Migrate,
    /// Make a database and a bucket prefix into a store.
    Init {
        /// Create the first file of `signing.kek_files` if it is missing.
        #[arg(long)]
        create_kek: bool,
    },
    /// The store's signing key.
    #[command(subcommand)]
    Key(KeyCommand),
    /// The tokens callers present.
    #[command(subcommand)]
    Token(TokenCommand),
    /// Print the SPKI pin clients compare.
    Pin,
    /// Ask the server on this machine whether it is ready, over its ops port.
    Health,
}

#[derive(Subcommand)]
enum TokenCommand {
    /// Make a token and print it, once.
    Create {
        /// What it may call.
        #[arg(long, value_enum)]
        scope: ScopeArg,
        /// What to call it in `token list`.
        #[arg(long)]
        label: String,
        /// How long it lives, such as `30days`; until revoked without it.
        #[arg(long, value_parser = humantime::parse_duration)]
        expires: Option<Duration>,
    },
    /// End a token. Once the database has it, a serving replica refuses it at
    /// once, or within 30 s if it misses the notice. Exits 1 if no note of it
    /// could be written to the bucket, without which restoring the database
    /// would bring the token back: run it again then.
    Revoke {
        /// The 16 hex digits after `reef_`.
        id: String,
    },
    /// Every token, without its secret.
    List,
}

#[derive(Clone, Copy, ValueEnum)]
enum ScopeArg {
    Read,
    Write,
    Admin,
}

impl From<ScopeArg> for Scope {
    fn from(scope: ScopeArg) -> Self {
        match scope {
            ScopeArg::Read => Self::Read,
            ScopeArg::Write => Self::Write,
            ScopeArg::Admin => Self::Admin,
        }
    }
}

#[derive(Subcommand)]
enum KeyCommand {
    /// Retire the current signing key and write a new one, and note both in
    /// the bucket. Exits 1 if the notes could not be written.
    Rotate {
        /// The KEK that sealed the current key is lost for good: retire that
        /// key without opening it, and delete a generated TLS identity that no
        /// KEK here opens. Every replica must then hold the first KEK of
        /// `signing.kek_files` here.
        #[arg(long)]
        lost_kek: bool,
    },
    /// Reseal every signing key and the TLS identity under the first KEK, and
    /// rewrite the keys' notes in the bucket. Exits 1 if they could not be
    /// written: run it again, and keep the old KEK listed until then.
    Rewrap,
}

fn read_config(path: Option<PathBuf>) -> Result<Config, StartError> {
    let path = path.ok_or_else(|| {
        StartError::Record("name a configuration with --config or REEF_STORE_CONFIG".to_owned())
    })?;
    let text = std::fs::read_to_string(&path)
        .map_err(|error| StartError::Record(format!("read {}: {error}", path.display())))?;
    Ok(Config::parse(&text)?)
}

/// A time as `token list` prints it.
fn moment(at: SystemTime) -> String {
    jiff::Timestamp::try_from(at).map_or_else(
        |_| "out of range".to_owned(),
        |at| at.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
    )
}

/// One line for each token: its id, scope, state, times and label.
fn token_lines(tokens: &[TokenInfo]) -> String {
    let mut lines = String::new();
    for token in tokens {
        let state = token.ended.map_or("live", |ended| ended.as_str());
        let expires = token.expires_at.map_or_else(|| "never".to_owned(), moment);
        let _ = writeln!(
            lines,
            "{}  {:5}  {state:7}  created {}  expires {expires}  {}",
            token.token_id,
            token.scope.as_str(),
            moment(token.created_at),
            token.label,
        );
    }
    lines
}

/// Serves until SIGTERM or SIGINT, or until the server has to stop by itself.
async fn serve(config: &Config) -> Result<ExitCode, StartError> {
    let listening = |kind| signal(kind).map_err(|source| StartError::Signal { source });
    let mut terminate = listening(SignalKind::terminate())?;
    let mut interrupt = listening(SignalKind::interrupt())?;
    let stop = async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    };
    tokio::pin!(stop);
    // A start that waits, as for another replica's migration, can be stopped.
    let server = tokio::select! {
        server = Server::start(config, Seams::default()) => server?,
        () = &mut stop => return Ok(ExitCode::SUCCESS),
    };
    Ok(match server.run(stop).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(ended) => {
            tracing::error!(error = %ended, "the server stopped itself");
            ExitCode::from(ended.exit_code())
        }
    })
}

/// Runs one command, its answer on stdout.
#[allow(clippy::print_stdout, reason = "a command's answer")]
async fn run(command: Command, config: &Config) -> Result<ExitCode, StartError> {
    let answer = match command {
        Command::Serve => return serve(config).await,
        Command::Token(TokenCommand::Create {
            scope,
            label,
            expires,
        }) => {
            let made = create_token(config, &SystemClock, scope.into(), &label, expires).await?;
            made.token.to_string()
        }
        Command::Token(TokenCommand::Revoke { id }) => {
            if revoke_token(config, None, &SystemClock, &id).await? {
                format!("revoked token {id}")
            } else {
                format!("token {id} was already revoked")
            }
        }
        Command::Token(TokenCommand::List) => {
            token_lines(&list_tokens(config, &SystemClock).await?)
                .trim_end()
                .to_owned()
        }
        Command::Pin => pin(config).await?,
        // 1 for no answer too: a supervisor reads it as unhealthy.
        Command::Health => {
            let (ready, body) = health(config).await.unwrap_or_else(|error| {
                tracing::error!(error = %error, "the server is not healthy");
                (false, String::new())
            });
            println!("{}", body.trim_end());
            return Ok(ExitCode::from(u8::from(!ready)));
        }
        Command::Migrate => {
            let applied = migrate(config, &SystemClock).await?;
            format!("applied {applied} migrations")
        }
        Command::Init { create_kek } => {
            config.validate()?;
            let bucket = Arc::new(S3Bucket::new(&config.bucket)?);
            let made = init(config, bucket, &SystemClock, create_kek).await?;
            format!(
                "initialized store {} with signing key {}",
                made.store_id, made.signing_key_id
            )
        }
        Command::Key(KeyCommand::Rotate { lost_kek }) => {
            let rotated = rotate_key(config, None, &SystemClock, lost_kek).await?;
            let mut answer = format!("the signing key is now {}", rotated.key_id);
            if let Some(pin) = rotated.dropped_pin {
                let _ = write!(
                    answer,
                    "\ndeleted the TLS identity pinned as {pin}: restart every replica, and have \
                     clients pin the key `reef-store pin` then prints"
                );
            }
            answer
        }
        Command::Key(KeyCommand::Rewrap) => {
            let moved = rewrap_keys(config, None).await?;
            format!("resealed {moved} signing keys under the first KEK")
        }
    };
    println!("{answer}");
    Ok(ExitCode::SUCCESS)
}

#[allow(clippy::print_stderr, reason = "why there is no log")]
fn main() -> anyhow::Result<ExitCode> {
    // A bad flag exits 2, as clap does.
    let cli = Cli::parse();
    let log = EnvLog::from_env()
        .and_then(|env| logging::init(env.filter.as_deref().unwrap_or("info"), env.format));
    if let Err(error) = log {
        eprintln!("reef-store: {error}");
        return Ok(ExitCode::from(2));
    }
    let config = match read_config(cli.config) {
        Ok(config) => config,
        Err(error) => {
            tracing::error!(error = %error, "cannot read the configuration");
            return Ok(ExitCode::from(2));
        }
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("start the async runtime")?;
    Ok(runtime
        .block_on(run(cli.command, &config))
        .unwrap_or_else(|error| {
            tracing::error!(error = %error, "the command failed");
            ExitCode::from(error.exit_code())
        }))
}
