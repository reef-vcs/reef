//! `reef-store`: the store server's binary. This part of R4.02 has its
//! operator commands.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use reef_client::logging::{LogFormat, stderr_layer};
use reef_store::bucket::S3Bucket;
use reef_store::clock::SystemClock;
use reef_store::config::Config;
use reef_store::{StartError, init, migrate, rewrap_keys, rotate_key};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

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
}

#[derive(Subcommand)]
enum KeyCommand {
    /// Retire the current signing key and write a new one.
    Rotate,
    /// Reseal every signing key under the first KEK.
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

async fn run(command: Command, config: &Config) -> Result<String, StartError> {
    Ok(match command {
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
        Command::Key(KeyCommand::Rotate) => {
            let key_id = rotate_key(config, &SystemClock).await?;
            format!("the signing key is now {key_id}")
        }
        Command::Key(KeyCommand::Rewrap) => {
            let moved = rewrap_keys(config).await?;
            format!("resealed {moved} signing keys under the first KEK")
        }
    })
}

#[allow(clippy::print_stdout, reason = "a command's answer")]
fn main() -> anyhow::Result<ExitCode> {
    // A bad flag exits 2, as clap does.
    let cli = Cli::parse();
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(stderr_layer(LogFormat::Auto))
        .with(filter)
        .init();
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
    Ok(match runtime.block_on(run(cli.command, &config)) {
        Ok(answer) => {
            println!("{answer}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            tracing::error!(error = %error, "the command failed");
            ExitCode::from(error.exit_code())
        }
    })
}
