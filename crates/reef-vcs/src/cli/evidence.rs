//! `reef evidence add`, `list`, `show` and `key generate` (R3.01, ADR
//! 0055): signed claims about a tree, such as a test run's result; and
//! `reef evidence artifact upload`, `show` and `read` (R3.02, ADR 0056): the
//! bytes evidence names by digest.
//!
//! `add` signs locally: it reads the revision (snapshotting `@` first),
//! builds the claim about its tree, signs it, and sends the envelope with
//! the commit id it read, so the link cannot name another tree than the one
//! signed. It signs with a session key (R3.03, ADR 0057): generated in this
//! process, certified by the daemon for `--identity` (the default identity,
//! or through a remote daemon the token's) as `--actor`, valid five
//! minutes, used for the one envelope and dropped, never written anywhere.
//! `--key` signs with a key file instead, whose evidence reads unbound.
//! `add --envelope` sends an envelope signed elsewhere. Either way `--artifact` files are uploaded
//! before the evidence is added, unless `--no-upload`, so evidence Reef's
//! own producer adds never names bytes the store lacks. `key generate`
//! writes a key pair and talks to no daemon. `show` prints `signature: valid` or `invalid` and exits 0
//! either way: valid means the signature checks out, never that the key is
//! trusted. Under it, `identity:` says which operator identity the key is
//! bound to and its status when the daemon first saw the object.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use reef_api::v1::{AddEvidenceRequest, GetChangeRequest, ListEvidenceRequest, ReadFileRequest};
use reef_client::evidence::session::Actor;
use reef_client::evidence::{self as format, Artifact, Claim, Outcome, PublicKey, SigningKey};
use reef_client::json::{self, Evidence, EvidenceAdded, EvidenceKey};
use reef_client::json::{ArtifactUploaded, EvidenceArtifact};
use reef_client::{ArtifactUpload, ClientError, UploadError, brief};
use reef_error::{Advice, ErrorKind};
use serde::Serialize;
use serde_json::{Map, Value};

use super::advice::AdviceCtx;
use super::identity::Pinned;
use super::out::{Out, TextRender, block};
use super::render::{now_ms, size, span};
use super::scope::{self, ScopeArgs};
use super::{CliError, Ctx};

/// Ids and key ids in text, by their first characters.
const ID_WIDTH: usize = 12;
/// `list`'s default `--limit`.
const LIST_LIMIT: usize = 100;
/// A change id in hex.
const CHANGE_ID_LEN: usize = 32;

/// `reef evidence`.
#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    #[command(subcommand)]
    command: EvidenceCommand,
}

#[derive(Debug, clap::Subcommand)]
enum EvidenceCommand {
    /// Sign a claim about a revision's tree with a session key; store it.
    #[command(
        after_help = "Example: reef evidence add --kind test --result pass --artifact test.log"
    )]
    Add(AddArgs),
    /// List evidence: of the repository, on a revision's tree, or linked to a change.
    #[command(
        visible_alias = "ls",
        after_help = "Example: reef evidence list -r @ --kind test"
    )]
    List(ListArgs),
    /// Show one evidence object, its statement, and whether its signature verifies.
    #[command(after_help = "Example: reef evidence show 3f9a --envelope | shasum -a 256")]
    Show(ShowArgs),
    /// Make signing keys.
    #[command(subcommand)]
    Key(KeyCommand),
    /// Store, show and read the files evidence names by digest.
    #[command(subcommand)]
    Artifact(ArtifactCommand),
}

#[derive(Debug, clap::Subcommand)]
enum ArtifactCommand {
    /// Upload files as artifacts, without evidence; resumes and skips bytes already stored.
    #[command(after_help = "Example: reef evidence artifact upload test.log coverage.xml")]
    Upload(UploadArgs),
    /// Show an artifact: whether its bytes are stored, its size, and the evidence naming it.
    #[command(after_help = "Example: reef evidence artifact show 3f9a")]
    Show(ArtifactArgs),
    /// Write an artifact's bytes to stdout, checking a whole read against its digest.
    #[command(after_help = "Example: reef evidence artifact read 3f9a > test.log")]
    Read(ReadArgs),
}

/// `reef evidence artifact upload`.
#[derive(Debug, clap::Args)]
struct UploadArgs {
    /// The files to upload.
    #[arg(value_name = "PATH", required = true)]
    paths: Vec<PathBuf>,
    #[command(flatten)]
    scope: ScopeArgs,
}

/// `reef evidence artifact show`.
#[derive(Debug, clap::Args)]
struct ArtifactArgs {
    /// The artifact's SHA-256, or a unique prefix of at least 4 hex digits.
    #[arg(value_name = "SHA256")]
    sha256: String,
    #[command(flatten)]
    scope: ScopeArgs,
}

/// `reef evidence artifact read`.
#[derive(Debug, clap::Args)]
struct ReadArgs {
    /// The artifact's SHA-256, or a unique prefix of at least 4 hex digits.
    #[arg(value_name = "SHA256")]
    sha256: String,
    /// The first byte to write; 0 by default.
    #[arg(long, value_name = "N", default_value_t = 0)]
    offset: u64,
    /// How many bytes to write; 0, the default, writes to the end.
    #[arg(long, value_name = "N", default_value_t = 0)]
    length: u64,
    #[command(flatten)]
    scope: ScopeArgs,
}

#[derive(Debug, clap::Subcommand)]
enum KeyCommand {
    /// Write a new ed25519 key to PATH (PKCS#8, mode 0600) and PATH.pub: a bare key, for scripts and trials.
    #[command(after_help = "Example: reef evidence key generate ~/.config/reef/ci.pem")]
    Generate {
        /// Where to write the private key; the public key goes to PATH.pub. Never overwritten.
        #[arg(value_name = "PATH")]
        path: PathBuf,
    },
}

/// `reef evidence add`.
#[derive(Debug, clap::Args)]
#[expect(clippy::struct_excessive_bools, reason = "clap flags")]
struct AddArgs {
    /// What was checked: test, build, lint, policy, or another lowercase kind.
    #[arg(long, value_name = "KIND")]
    kind: Option<String>,
    /// How it came out: pass, fail, or error (no verdict).
    #[arg(long, value_name = "RESULT", value_parser = ["pass", "fail", "error"])]
    result: Option<String>,
    /// Sign with this key file; it reads unbound.
    #[arg(long, value_name = "PEM")]
    key: Option<PathBuf>,
    /// The identity to sign as [default: yours, or a remote token's].
    #[arg(long, value_name = "NAME", conflicts_with = "key")]
    identity: Option<String>,
    /// agent (default), executor, or human (declared).
    #[arg(long, value_parser = ["agent", "executor", "human"], conflicts_with = "key")]
    actor: Option<String>,
    /// With --actor human: approve it with a passkey first.
    #[arg(long, conflicts_with_all = ["key", "keyless", "envelope", "public_key"])]
    verified: bool,
    /// Print the approval page's URL, not open it.
    #[arg(long, requires = "verified", conflicts_with_all = ["key", "keyless", "envelope", "public_key"])]
    print_url: bool,
    /// Sign keyless (Sigstore).
    #[arg(long, conflicts_with_all = ["key", "identity"])]
    keyless: bool,
    /// With --keyless, the OIDC token's file (0600); else `SIGSTORE_ID_TOKEN` or GitHub Actions' token.
    #[arg(long, value_name = "PATH", requires = "keyless", hide = true, conflicts_with_all = ["key", "identity", "envelope", "public_key"])]
    oidc_token_file: Option<PathBuf>,
    /// The change whose tree it is about [default: the workspace's change].
    #[arg(short = 'r', long, value_name = "REV")]
    revision: Option<String>,
    /// The target covered [default: the whole check].
    #[arg(long, value_name = "TARGET")]
    target: Option<String>,
    /// Start time: RFC 3339, or an age such as 5m [default: now].
    #[arg(long, value_name = "TIME")]
    started: Option<String>,
    /// When it finished [default: now].
    #[arg(long, value_name = "TIME")]
    finished: Option<String>,
    /// A file the check produced, uploaded first; repeatable.
    #[arg(long, value_name = "PATH")]
    artifact: Vec<PathBuf>,
    /// Record --artifact files by digest only.
    #[arg(long, conflicts_with_all = ["envelope", "public_key"])]
    no_upload: bool,
    /// A KEY=VALUE note in the claim; repeatable.
    #[arg(long, value_name = "KEY=VALUE")]
    annotation: Vec<String>,
    /// Send this DSSE envelope, signed elsewhere.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["kind", "result", "key", "identity", "actor", "keyless", "target", "started", "finished", "annotation"], requires = "public_key")]
    envelope: Option<PathBuf>,
    /// Its signer's public key, SPKI PEM.
    #[arg(long, value_name = "PEM", requires = "envelope", conflicts_with_all = ["kind", "result", "key", "identity", "actor", "keyless", "target", "started", "finished", "annotation"])]
    public_key: Option<PathBuf>,
    #[command(flatten)]
    scope: ScopeArgs,
}

/// `reef evidence list`.
#[derive(Debug, clap::Args)]
struct ListArgs {
    /// Evidence on this revision's tree [default: the repository's, all of it].
    #[arg(short = 'r', long, value_name = "REV", conflicts_with = "tree")]
    revision: Option<String>,
    /// Evidence on this tree id.
    #[arg(long, value_name = "ID")]
    tree: Option<String>,
    /// Evidence added for this change, on any tree it had.
    #[arg(long, value_name = "CHANGE")]
    change: Option<String>,
    /// Only this kind; repeatable.
    #[arg(long, value_name = "KIND")]
    kind: Vec<String>,
    /// Only this result; repeatable.
    #[arg(long, value_name = "RESULT", value_parser = ["pass", "fail", "error"])]
    result: Vec<String>,
    /// Only this target.
    #[arg(long, value_name = "TARGET")]
    target: Option<String>,
    /// Only evidence signed by this key id; repeatable.
    #[arg(long = "key", value_name = "KEY_ID")]
    key: Vec<String>,
    /// Only evidence whose key is certified for this identity, whatever its status; repeatable.
    #[arg(long, value_name = "NAME")]
    identity: Vec<String>,
    /// Only evidence this executor job accepted, by its full id.
    #[arg(long, value_name = "JOB_ID")]
    job: Option<String>,
    /// Show at most this many; 0 for all. A cut is noted on stderr.
    #[arg(long, value_name = "N", default_value_t = LIST_LIMIT)]
    limit: usize,
    /// Read the last snapshot instead of snapshotting the workspace first.
    #[arg(long)]
    no_snapshot: bool,
    #[command(flatten)]
    scope: ScopeArgs,
}

/// `reef evidence show`.
#[derive(Debug, clap::Args)]
struct ShowArgs {
    /// The evidence id, or a unique prefix of at least 4 hex digits.
    #[arg(value_name = "ID")]
    id: String,
    /// Print the canonical envelope's bytes alone, whose SHA-256 is the id.
    #[arg(long)]
    envelope: bool,
    #[command(flatten)]
    scope: ScopeArgs,
}

impl Args {
    /// Whether the command runs without a daemon (`key generate`).
    pub(crate) fn is_offline(&self) -> bool {
        matches!(self.command, EvidenceCommand::Key(_))
    }

    /// Whether the command is `artifact read`, whose stdout is the bytes
    /// unless `-o` asks for JSON.
    pub(crate) fn is_artifact_read(&self) -> bool {
        matches!(
            self.command,
            EvidenceCommand::Artifact(ArtifactCommand::Read(_))
        )
    }

    /// Runs an offline command.
    pub(crate) fn run_offline(self, out: &Out) -> Result<(), CliError> {
        match self.command {
            EvidenceCommand::Key(KeyCommand::Generate { path }) => generate(out, &path),
            _ => Ok(()),
        }
    }
}

/// Runs a command that talks to the daemon. `add` reads and checks its
/// key, claim and files before it connects, so a refused key file neither
/// starts a daemon nor registers a repository.
pub(crate) async fn run(global: &super::Global, out: &Out, args: Args) -> Result<(), CliError> {
    match args.command {
        EvidenceCommand::Add(args) => {
            let prepared = prepare(&args)?;
            // Boxed: with the keyless path the add's future is large.
            Box::pin(add(&super::connect(global, out).await?, args, prepared)).await
        }
        EvidenceCommand::List(args) => {
            check_key_ids(&args.key)?;
            Box::pin(list(&super::connect(global, out).await?, args)).await
        }
        EvidenceCommand::Show(args) => show(&super::connect(global, out).await?, args).await,
        EvidenceCommand::Key(KeyCommand::Generate { path }) => generate(out, &path),
        EvidenceCommand::Artifact(ArtifactCommand::Upload(args)) => {
            for path in &args.paths {
                std::fs::metadata(path).map_err(|source| CliError::Io {
                    op: "read",
                    path: path.clone(),
                    source,
                })?;
            }
            upload_files(&super::connect(global, out).await?, args).await
        }
        EvidenceCommand::Artifact(ArtifactCommand::Show(args)) => {
            show_artifact(&super::connect(global, out).await?, args).await
        }
        EvidenceCommand::Artifact(ArtifactCommand::Read(args)) => {
            read_artifact(&super::connect(global, out).await?, args).await
        }
    }
}

/// `--key` filters must be full key ids: the text output shows 12 digits,
/// and a prefix would silently match nothing.
fn check_key_ids(key_ids: &[String]) -> Result<(), CliError> {
    let full = |id: &str| {
        id.len() == format::keys::KEY_ID_LEN
            && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    match key_ids.iter().find(|id| !full(id)) {
        None => Ok(()),
        Some(id) => Err(refused(
            ErrorKind::InvalidArgument,
            format!("--key {id:?} is not a full key id (64 lowercase hex digits)"),
            Advice::hint(
                "Filter by the full key id: `reef evidence show <id>` prints an object's key, and `-o json` lists print `key_id` whole.",
            ),
        )),
    }
}

fn refused(kind: ErrorKind, message: String, advice: Advice) -> CliError {
    CliError::Refused {
        kind,
        message,
        advice: Some(advice),
    }
}

fn read_file(path: &Path) -> Result<Vec<u8>, CliError> {
    std::fs::read(path).map_err(|source| CliError::Io {
        op: "read",
        path: path.to_owned(),
        source,
    })
}

/// `<path>.pub`.
fn public_path(path: &Path) -> PathBuf {
    let mut text = path.as_os_str().to_owned();
    text.push(".pub");
    PathBuf::from(text)
}

/// `reef evidence key generate <path>`.
fn generate(out: &Out, path: &Path) -> Result<(), CliError> {
    let public = public_path(path);
    for existing in [path, public.as_path()] {
        if existing.symlink_metadata().is_ok() {
            return Err(refused(
                ErrorKind::AlreadyExists,
                format!("{} exists; a key is never overwritten", existing.display()),
                Advice::hint("Pick another path, or remove the old key pair first."),
            ));
        }
    }
    let (private_pem, public_pem) = SigningKey::generate().map_err(|error| {
        refused(
            ErrorKind::Internal,
            error.to_string(),
            Advice::hint("Run it again."),
        )
    })?;
    let key_id = PublicKey::from_pem(&public_pem)
        .map_err(|error| refused(ErrorKind::Internal, error.to_string(), Advice::default()))?
        .id()
        .to_string();
    write_pair(path, &public, &private_pem, &public_pem)?;
    let key = EvidenceKey {
        key_id,
        path: path.display().to_string(),
        public_key_path: public.display().to_string(),
    };
    out.object(&GeneratedKey(key))
}

/// Writes a new key pair: `private` with mode 0600, then `public`, each
/// created new. A failure part way removes what this call wrote, so no
/// private key is left without its public key. A file that appeared
/// meanwhile (`create_new` refused it) is not this call's and stays.
fn write_pair(
    private: &Path,
    public: &Path,
    private_pem: &str,
    public_pem: &str,
) -> Result<(), CliError> {
    let write = |target: &Path, text: &str, mode: u32| -> Result<(), CliError> {
        let io = |source| CliError::Io {
            op: "write",
            path: target.to_owned(),
            source,
        };
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(target)
            .map_err(io)?;
        file.write_all(text.as_bytes()).map_err(io)?;
        file.sync_all().map_err(io)
    };
    let ours = |error: &CliError| !matches!(error, CliError::Io { source, .. } if source.kind() == io::ErrorKind::AlreadyExists);
    if let Err(error) = write(private, private_pem, 0o600) {
        if ours(&error) {
            let _ = std::fs::remove_file(private);
        }
        return Err(error);
    }
    if let Err(error) = write(public, public_pem, 0o644) {
        let _ = std::fs::remove_file(private);
        if ours(&error) {
            let _ = std::fs::remove_file(public);
        }
        return Err(error);
    }
    Ok(())
}

/// The private key at `path`, refused when its group or others can read
/// it. The mode is read from the open file, so it is the file read.
fn load_key(path: &Path) -> Result<SigningKey, CliError> {
    use std::io::Read as _;
    let io = |source| CliError::Io {
        op: "read",
        path: path.to_owned(),
        source,
    };
    let mut file = std::fs::File::open(path).map_err(io)?;
    let mode = file.metadata().map_err(io)?.permissions().mode();
    if mode & 0o077 != 0 {
        return Err(refused(
            ErrorKind::PermissionDenied,
            format!(
                "{} is readable by others (mode {:o}); a signing key must be private",
                path.display(),
                mode & 0o777
            ),
            Advice::hint(format!("chmod 600 {}", path.display())),
        ));
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|_| {
        refused(
            ErrorKind::InvalidArgument,
            format!("{} is not a PEM file", path.display()),
            key_advice(),
        )
    })?;
    SigningKey::from_pkcs8_pem(&text).map_err(|error| {
        refused(
            ErrorKind::InvalidArgument,
            format!("{}: {error}", path.display()),
            key_advice(),
        )
    })
}

fn key_advice() -> Advice {
    Advice::hint(
        "Pass an ed25519 private key in PKCS#8 PEM: `reef evidence key generate <path>` writes one, as does OpenSSL 3's `openssl genpkey -algorithm ed25519`.",
    )
}

/// A time flag: RFC 3339, or a duration before now; `None`: now.
fn time_flag(flag: &str, text: Option<&str>) -> Result<SystemTime, CliError> {
    let hint = || {
        Advice::hint(
            "Give an RFC 3339 time from 1970 to 9999, such as 2026-11-05T10:00:00Z, or a duration ago such as 90s.",
        )
    };
    let at = match text {
        None => return Ok(SystemTime::now()),
        Some(text) => super::history::when(text).map_err(|message| {
            refused(
                ErrorKind::InvalidArgument,
                format!("--{flag}: {message}"),
                hint(),
            )
        })?,
    };
    match format::statement::format_time(flag, at) {
        Ok(_) => Ok(at),
        Err(_) => Err(refused(
            ErrorKind::InvalidArgument,
            format!("--{flag}: evidence times are from 1970-01-01 to 9999-12-31"),
            hint(),
        )),
    }
}

fn invalid_claim(message: String) -> CliError {
    CliError::Precheck {
        kind: ErrorKind::InvalidArgument,
        reason: reef_api::error::INVALID_EVIDENCE,
        message,
        advice: Advice::hint(
            "Kinds are lowercase letters, digits and '-', starting with a letter, at most 63; a target is 1 to 512 bytes with no control characters.",
        ),
    }
}

/// The claim `args` describe.
fn claim_of(args: &AddArgs) -> Result<Claim, CliError> {
    let kind = args.kind.clone().unwrap_or_default();
    if !format::verify::is_kind(&kind) {
        return Err(invalid_claim(format!("{kind:?} is not an evidence kind")));
    }
    if let Some(problem) = args
        .target
        .as_deref()
        .and_then(format::verify::target_problem)
    {
        return Err(invalid_claim(format!("--target: {problem}")));
    }
    let result = Outcome::parse(args.result.as_deref().unwrap_or_default())
        .ok_or_else(|| invalid_claim("--result is pass, fail or error".into()))?;
    let started_on = time_flag("started", args.started.as_deref())?;
    let finished_on = match args.finished.as_deref() {
        None => SystemTime::now().max(started_on),
        text => time_flag("finished", text)?,
    };
    if finished_on < started_on {
        return Err(invalid_claim("--finished is before --started".into()));
    }
    let mut artifacts = Vec::with_capacity(args.artifact.len());
    for path in &args.artifact {
        let file = std::fs::File::open(path).map_err(|source| CliError::Io {
            op: "read",
            path: path.clone(),
            source,
        })?;
        let sha256 = format::sha256_hex_of(file).map_err(|source| CliError::Io {
            op: "read",
            path: path.clone(),
            source,
        })?;
        let name = path.file_name().map_or_else(
            || path.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        artifacts.push(Artifact {
            name,
            sha256,
            uri: None,
            media_type: None,
        });
    }
    let mut annotations = Map::new();
    for pair in &args.annotation {
        let Some((key, value)) = pair.split_once('=').filter(|(key, _)| !key.is_empty()) else {
            return Err(refused(
                ErrorKind::InvalidArgument,
                format!("--annotation {pair:?} is not KEY=VALUE"),
                Advice::hint("Give each note as KEY=VALUE, such as --annotation runner=ci-7."),
            ));
        };
        annotations.insert(key.to_owned(), Value::from(value));
    }
    Ok(Claim {
        kind,
        result,
        target: args.target.clone(),
        started_on,
        finished_on,
        artifacts,
        annotations,
    })
}

/// What `add` reads before it connects: the key and claim to sign, or the
/// envelope and public key to send; and the artifact files to upload, each
/// with the digest the evidence names.
struct Prepared {
    signing: Option<(Signer, Claim)>,
    given: Option<(Vec<u8>, Vec<u8>)>,
    uploads: Vec<(PathBuf, String)>,
}

/// What signs a claim: a key file, or a session key issued at the add.
enum Signer {
    /// `--key`: a bare key.
    File(SigningKey),
    /// A session key for `identity` (empty: the default) as `actor`.
    Session { identity: String, actor: Actor },
    /// A key a person approves with a passkey for this one claim (R3.43),
    /// for `identity` (empty: the default).
    Verified { identity: String },
    /// A keyless key as `actor` (R3.42), with the OIDC token from this file
    /// or the environment.
    Keyless {
        actor: Actor,
        token_file: Option<PathBuf>,
    },
}

/// How long `add`'s session key lives: it signs one envelope.
const SESSION_KEY_LIFETIME: std::time::Duration = std::time::Duration::from_mins(5);

/// The artifact digests an envelope's payload names, read without checking
/// its signature (the daemon checks it); empty when it does not parse.
fn envelope_digests(envelope: &[u8]) -> Vec<String> {
    let Ok(envelope) = serde_json::from_slice::<format::Envelope>(envelope) else {
        return Vec::new();
    };
    envelope
        .payload_bytes()
        .and_then(|payload| serde_json::from_slice::<format::Statement>(&payload).ok())
        .map(|statement| {
            statement
                .predicate
                .artifacts
                .iter()
                .filter_map(|artifact| artifact.digest.get("sha256").cloned())
                .collect()
        })
        .unwrap_or_default()
}

/// The SHA-256 of the file at `path`.
fn file_digest(path: &Path) -> Result<String, CliError> {
    let io = |source| CliError::Io {
        op: "read",
        path: path.to_owned(),
        source,
    };
    format::sha256_hex_of(std::fs::File::open(path).map_err(io)?).map_err(io)
}

/// `add`'s local work, before any call: the key file's mode and contents,
/// the claim (checked as the daemon would, on a placeholder tree), the
/// artifacts' digests, or the envelope and public key files.
fn prepare(args: &AddArgs) -> Result<Prepared, CliError> {
    if args.envelope.is_none() && (args.kind.is_none() || args.result.is_none()) {
        return Err(CliError::Usage(
            "give --kind and --result to sign a claim, or --envelope and --public-key to send one signed elsewhere".into(),
        ));
    }
    // The key and the claim before any call: a bad key sends nothing.
    let signing = match (&args.envelope, &args.key) {
        (None, Some(key)) => Some((Signer::File(load_key(key)?), claim_of(args)?)),
        (None, None) if args.keyless => Some((
            Signer::Keyless {
                actor: Actor::parse(args.actor.as_deref().unwrap_or("agent"))
                    .unwrap_or(Actor::Agent),
                token_file: args.oidc_token_file.clone(),
            },
            claim_of(args)?,
        )),
        (None, None) if args.verified => {
            if args.actor.as_deref() != Some("human") {
                return Err(CliError::Usage(
                    "--verified signs as a person: give --actor human".into(),
                ));
            }
            Some((
                Signer::Verified {
                    identity: args.identity.clone().unwrap_or_default(),
                },
                claim_of(args)?,
            ))
        }
        (None, None) => Some((
            Signer::Session {
                identity: args.identity.clone().unwrap_or_default(),
                actor: Actor::parse(args.actor.as_deref().unwrap_or("agent"))
                    .unwrap_or(Actor::Agent),
            },
            claim_of(args)?,
        )),
        _ => None,
    };
    let given = match &args.envelope {
        Some(path) => {
            let public = args.public_key.as_deref().unwrap_or(Path::new(""));
            let text = String::from_utf8(read_file(public)?).unwrap_or_default();
            let key = PublicKey::from_pem(&text).map_err(|error| {
                refused(
                    ErrorKind::InvalidArgument,
                    format!("{}: {error}", public.display()),
                    Advice::hint(
                        "Pass the signer's public key as SPKI PEM (-----BEGIN PUBLIC KEY-----), as <path>.pub from `reef evidence key generate`.",
                    ),
                )
            })?;
            Some((read_file(path)?, key.spki().to_vec()))
        }
        None => None,
    };
    // Each file with the digest the evidence names: the claim's, hashed
    // above, or the envelope's, which must name it.
    let uploads = match (&signing, &given) {
        _ if args.no_upload => Vec::new(),
        (Some((_, claim)), _) => args
            .artifact
            .iter()
            .cloned()
            .zip(claim.artifacts.iter().map(|a| a.sha256.clone()))
            .collect(),
        (None, Some((envelope, _))) => {
            let named = envelope_digests(envelope);
            let mut uploads = Vec::with_capacity(args.artifact.len());
            for path in &args.artifact {
                let digest = file_digest(path)?;
                if !named.contains(&digest) {
                    return Err(CliError::Usage(format!(
                        "--artifact {}: its sha256 {digest} is not among the envelope's artifacts; nothing was sent",
                        path.display()
                    )));
                }
                uploads.push((path.clone(), digest));
            }
            uploads
        }
        (None, None) => Vec::new(),
    };
    if let Some((_, claim)) = &signing {
        let placeholder = format::TreeDigest::git(&"0".repeat(40))
            .map_err(|error| invalid_claim(error.to_string()))?;
        claim
            .statement(&placeholder)
            .map_err(|error| invalid_claim(error.to_string()))?;
    }
    Ok(Prepared {
        signing,
        given,
        uploads,
    })
}

/// Uploads the file at `path` as an artifact of `repo`, naming it by
/// `sha256` when the evidence already does (the daemon then refuses bytes
/// that changed since with `ARTIFACT_DIGEST_MISMATCH`), else hashing it.
/// Each chunk is one call within the RPC deadline.
async fn upload(
    ctx: &Ctx,
    repo: &str,
    path: &Path,
    sha256: Option<&str>,
) -> Result<ArtifactUpload, CliError> {
    let chunks = std::fs::metadata(path).map_or(2, |metadata| metadata.len() / (1 << 20) + 2);
    let deadline = ctx
        .timeout
        .saturating_mul(u32::try_from(chunks).unwrap_or(u32::MAX));
    let uploading = ctx.client.upload_artifact_file_as(repo, path, sha256);
    match tokio::time::timeout(deadline, uploading).await {
        Ok(Ok(upload)) => Ok(upload),
        Ok(Err(UploadError::Client(error))) => Err(CliError::Daemon(error)),
        Ok(Err(UploadError::Io { path, source })) => Err(CliError::Io {
            op: "read",
            path,
            source,
        }),
        Ok(Err(UploadError::Changed { path })) => Err(refused(
            ErrorKind::Conflict,
            format!("{} changed while it was uploaded", path.display()),
            Advice::hint("Upload it again once whatever writes it has finished."),
        )),
        Ok(Err(error)) => Err(refused(
            ErrorKind::Internal,
            error.to_string(),
            Advice::default(),
        )),
        Err(_) => Err(CliError::Timeout { after: deadline }),
    }
}

/// `reef evidence artifact upload`.
async fn upload_files(ctx: &Ctx, args: UploadArgs) -> Result<(), CliError> {
    let scope = scope::resolve(ctx, &args.scope).await?;
    let advice = AdviceCtx::new(&scope);
    let mut uploaded = Vec::with_capacity(args.paths.len());
    for path in &args.paths {
        let done = upload(ctx, &scope.repo_id, path, None)
            .await
            .map_err(|error| advice.refine(error))?;
        uploaded.push(ArtifactUploaded {
            artifact: json::Artifact::from(&done.artifact),
            created: done.created,
            path: path.display().to_string(),
        });
    }
    ctx.out.object(&Uploaded(uploaded))
}

/// `reef evidence artifact show`.
async fn show_artifact(ctx: &Ctx, args: ArtifactArgs) -> Result<(), CliError> {
    let scope = scope::resolve(ctx, &args.scope).await?;
    let advice = AdviceCtx::new(&scope);
    let response = ctx
        .call(ctx.client.get_artifact(&scope.repo_id, &args.sha256))
        .await
        .map_err(|error| advice.refine(error))?;
    let artifact = json::Artifact::from(&response.artifact.unwrap_or_default());
    ctx.out.object_with(&ShownArtifact(artifact), |shown| {
        brief::Artifact::from(&shown.0)
    })
}

/// `reef evidence artifact read`: the bytes on stdout as they stream, or
/// with `-o json` or `-o brief`, the record, read with `GetArtifact` as
/// `show` reads it, so no bytes are streamed for it. A stream that ends in
/// an error after data (`ARTIFACT_DAMAGED`) has written bytes that are not
/// the artifact: stderr says so, and the command fails.
async fn read_artifact(ctx: &Ctx, args: ReadArgs) -> Result<(), CliError> {
    if ctx.out.is_json() {
        let ReadArgs { sha256, scope, .. } = args;
        return show_artifact(ctx, ArtifactArgs { sha256, scope }).await;
    }
    let scope = scope::resolve(ctx, &args.scope).await?;
    let advice = AdviceCtx::new(&scope);
    let mut stream = ctx
        .call(
            ctx.client
                .read_artifact(&scope.repo_id, &args.sha256, args.offset, args.length),
        )
        .await
        .map_err(|error| advice.refine(error))?;
    let first = ctx
        .call(async { stream.message().await.map_err(ClientError::from) })
        .await
        .map_err(|error| advice.refine(error))?
        .unwrap_or_default();
    if !ctx.out.raw_open(&first.data)? {
        return Ok(());
    }
    let mut written = first.data.len();
    loop {
        match ctx
            .call(async { stream.message().await.map_err(ClientError::from) })
            .await
        {
            Ok(Some(message)) => {
                if !ctx.out.raw_open(&message.data)? {
                    return Ok(());
                }
                written += message.data.len();
            }
            Ok(None) => return Ok(()),
            Err(error) => {
                if written > 0 {
                    ctx.out.note(&format!(
                        "reef: the {written} bytes written are not the artifact: discard them"
                    ));
                }
                return Err(advice.refine(error));
            }
        }
    }
}

/// `reef evidence add`, once [`prepare`] has read its files.
#[expect(clippy::too_many_lines, reason = "add's steps, in their order")]
async fn add(ctx: &Ctx, args: AddArgs, prepared: Prepared) -> Result<(), CliError> {
    let Prepared {
        signing,
        given,
        uploads,
    } = prepared;
    let scope = scope::resolve(ctx, &args.scope).await?;
    let advice = AdviceCtx::new(&scope);
    let revision = args
        .revision
        .clone()
        .or_else(|| signing.is_some().then(|| "@".to_owned()));
    // The revision as the CLI reads it, after a snapshot when it is `@`.
    let change = match &revision {
        Some(revision) => Some(
            ctx.call(ctx.client.get_change(GetChangeRequest {
                repo: scope.repo_id.clone(),
                workspace: scope.workspace_id(),
                revision: revision.clone(),
                ..GetChangeRequest::default()
            }))
            .await
            .map_err(|error| advice.refine(error))?
            .change
            .unwrap_or_default(),
        ),
        None => None,
    };
    if let Some(change) = &change
        && (change.conflict || change.tree_id.is_empty())
    {
        return Err(CliError::Precheck {
            kind: ErrorKind::Conflict,
            reason: reef_api::error::CONFLICTED_REVISION,
            message: format!(
                "commit {} is conflicted, so it has no single tree for evidence to be about",
                change.commit_id
            ),
            advice: Advice::hint(
                "Resolve the conflict first; a conflicted change has no tree to test.",
            ),
        });
    }
    // The bytes first: evidence never names an artifact this add meant to
    // store and did not. Before signing, too, so a long upload cannot
    // outlive the session key; but after checking, as far as a client can,
    // that the key will be issued, so a refusal leaves no orphan artifacts.
    if !uploads.is_empty()
        && let Some((Signer::Session { identity, actor }, _)) = &signing
    {
        precheck_session(ctx, identity, *actor)
            .await
            .map_err(|error| advice.refine(error))?;
    }
    for (path, sha256) in &uploads {
        upload(ctx, &scope.repo_id, path, Some(sha256))
            .await
            .map_err(|error| advice.refine(error))?;
    }
    let (envelope, public_key) = match (signing, given) {
        (Some((signer, claim)), _) => {
            let tree_id = change
                .as_ref()
                .map(|c| c.tree_id.as_str())
                .unwrap_or_default();
            let repository = ctx
                .call(ctx.client.get_repository(&scope.repo_id))
                .await
                .map_err(|error| advice.refine(error))?
                .repository
                .unwrap_or_default();
            let tree = match repository.backend.as_str() {
                "reef" => format::TreeDigest::reef(tree_id),
                _ => format::TreeDigest::git(tree_id),
            }
            .map_err(|error| invalid_claim(error.to_string()))?;
            // A session key lives in this function only: it signs the one
            // envelope and is dropped, its PKCS#8 text wiped.
            let issued;
            let approved;
            let key = match &signer {
                Signer::File(key) => key,
                Signer::Verified { identity } => {
                    // The approval binds the statement's exact bytes, which
                    // `claim.sign` below writes again.
                    let statement = claim
                        .payload(&tree)
                        .map_err(|error| invalid_claim(error.to_string()))?;
                    let change = change.as_ref().ok_or_else(|| {
                        CliError::Usage("--verified signs a claim about a revision".into())
                    })?;
                    approved = Box::pin(super::verified::approved_key(
                        ctx,
                        super::verified::Asked {
                            repo: &scope.repo_id,
                            workspace: scope.workspace_id(),
                            identity,
                            change,
                            statement: &statement,
                        },
                        args.print_url,
                    ))
                    .await
                    .map_err(|error| advice.refine(error))?;
                    &approved
                }
                Signer::Session { identity, actor } => {
                    issued = super::identity::issue_key(
                        ctx,
                        identity,
                        *actor,
                        Some(SESSION_KEY_LIFETIME),
                        "",
                    )
                    .await
                    .map_err(|error| advice.refine(error))?;
                    &issued.signing_key
                }
                Signer::Keyless { actor, token_file } => {
                    issued = super::identity::keyless_key(ctx, *actor, "", token_file.clone())
                        .await
                        .map_err(|error| advice.refine(error))?;
                    &issued.signing_key
                }
            };
            let envelope = claim
                .sign(&tree, key)
                .map_err(|error| invalid_claim(error.to_string()))?
                .to_bytes();
            (envelope, key.public_key().spki().to_vec())
        }
        (None, Some(given)) => given,
        (None, None) => {
            return Err(CliError::Usage(
                "give --kind and --result, or --envelope and --public-key".into(),
            ));
        }
    };
    let response = ctx
        .call(ctx.client.add_evidence(AddEvidenceRequest {
            repo: scope.repo_id.clone(),
            workspace: scope.workspace_id(),
            envelope,
            public_key,
            revision: change.map(|c| c.commit_id).unwrap_or_default(),
        }))
        .await
        .map_err(|error| advice.refine(error))?;
    let added = EvidenceAdded {
        evidence: Evidence::from(&response.evidence.unwrap_or_default()),
        created: response.created,
    };
    ctx.out.object(&Added(added))
}

/// What a client can check before `add` uploads anything that the session
/// key it will ask for is issuable: the identity exists and is live
/// (`GetIdentity`; on the socket an empty one is the default), a `ci`
/// identity is not asked for over the socket, and `human` is asked for
/// neither through a remote daemon nor for a `ci` identity. Through a
/// remote daemon the token's own link cannot be read (`ListRemoteTokens`
/// is ADMIN), so an empty identity, and whether a named one is the token's,
/// are left to the daemon.
async fn precheck_session(ctx: &Ctx, identity: &str, actor: Actor) -> Result<(), CliError> {
    let remote = ctx.client.remote().is_some();
    let refused = |rule: &str, message: String, hint: &str| CliError::Precheck {
        kind: ErrorKind::PermissionDenied,
        reason: reef_api::error::SESSION_KEY_REFUSED,
        message: format!("{message} ({rule}); nothing was uploaded"),
        advice: Advice::hint(hint),
    };
    if remote && actor == Actor::Human {
        return Err(refused(
            "human_over_remote",
            "a key declared human is never issued through a remote daemon".into(),
            "--actor human is issued only on the daemon's machine; through a remote daemon, use --actor agent or executor.",
        ));
    }
    if remote && identity.is_empty() {
        return Ok(());
    }
    let found = ctx
        .call(ctx.client.get_identity(identity))
        .await?
        .identity
        .unwrap_or_default();
    if let Some(revocation) = &found.revocation {
        let at = revocation
            .revoked_at
            .as_ref()
            .map(json::rfc3339)
            .unwrap_or_default();
        return Err(CliError::Precheck {
            kind: ErrorKind::Conflict,
            reason: reef_api::error::IDENTITY_REVOKED,
            message: format!(
                "identity {} was revoked at {at}; nothing was uploaded",
                found.name
            ),
            advice: Advice::hint("A revoked identity gets no keys: use another identity."),
        });
    }
    let ci = found.kind() == reef_api::v1::IdentityKind::Ci;
    if ci && actor == Actor::Human {
        return Err(refused(
            "human_for_ci",
            format!("a ci identity's keys are never human: {}", found.name),
            "A ci identity's keys are agent or executor: drop --actor human.",
        ));
    }
    if ci && !remote {
        return Err(refused(
            "ci_over_socket",
            format!(
                "ci identity {}'s keys are never issued over the socket",
                found.name
            ),
            "A ci identity's keys are issued only to a remote token linked to it (`reef remote token create <name> --scope write --identity <ci>`); on this machine, use a person identity.",
        ));
    }
    Ok(())
}

/// A change id for `--change`: a full one as given, else what the
/// revision `text` names.
async fn change_id(ctx: &Ctx, scope: &scope::Scope, text: &str) -> Result<String, CliError> {
    if text.len() == CHANGE_ID_LEN {
        return Ok(text.to_owned());
    }
    let change = ctx
        .call(ctx.client.get_change(GetChangeRequest {
            repo: scope.repo_id.clone(),
            workspace: scope.workspace_id(),
            revision: text.to_owned(),
            skip_snapshot: true,
            ..GetChangeRequest::default()
        }))
        .await?;
    Ok(change.change.unwrap_or_default().change_id)
}

/// `reef evidence list`.
async fn list(ctx: &Ctx, args: ListArgs) -> Result<(), CliError> {
    let scope = scope::resolve(ctx, &args.scope).await?;
    let advice = AdviceCtx {
        snapshots_first: true,
        ..AdviceCtx::new(&scope)
    };
    let change = match &args.change {
        Some(text) => change_id(ctx, &scope, text)
            .await
            .map_err(|error| advice.refine(error))?,
        None => String::new(),
    };
    let request = ListEvidenceRequest {
        repo: scope.repo_id.clone(),
        workspace: scope.workspace_id(),
        revision: args.revision.unwrap_or_default(),
        tree_id: args.tree.unwrap_or_default(),
        change_id: change,
        kinds: args.kind,
        results: args
            .result
            .iter()
            .filter_map(|name| json::evidence_result_of(name))
            .map(i32::from)
            .collect(),
        target: args.target.unwrap_or_default(),
        key_ids: args.key,
        identities: args.identity,
        job_id: args.job.unwrap_or_default(),
        skip_snapshot: args.no_snapshot,
        ..ListEvidenceRequest::default()
    };
    let by_change = !request.change_id.is_empty();
    let limited = ctx
        .call(ctx.client.list_evidence(request, args.limit))
        .await
        .map_err(|error| advice.refine(error))?;
    if limited.more {
        ctx.out.note(&format!(
            "reef: showing the newest {} objects; --limit 0 shows all",
            limited.items.len()
        ));
    }
    let lines = Lines {
        items: limited.items.iter().map(Evidence::from).collect(),
        by_change,
    };
    ctx.out
        .object_with(&lines, |lines| -> Vec<brief::Evidence<'_>> {
            lines.items.iter().map(brief::Evidence::from).collect()
        })
}

/// `reef evidence show`.
async fn show(ctx: &Ctx, args: ShowArgs) -> Result<(), CliError> {
    let scope = scope::resolve(ctx, &args.scope).await?;
    let advice = AdviceCtx::new(&scope);
    let response = ctx
        .call(ctx.client.get_evidence(&scope.repo_id, &args.id))
        .await
        .map_err(|error| advice.refine(error))?;
    let evidence = response.evidence.unwrap_or_default();
    if args.envelope {
        return ctx.out.raw(&evidence.envelope);
    }
    let evidence = Evidence::from(&evidence);
    let pinned = match evidence.identity.as_ref().and_then(|i| i.key.as_ref()) {
        Some(key) if !ctx.out.is_json() && key.presence.as_deref() == Some("user_verified") => {
            pinned_at_trunk(ctx, &scope, key).await
        }
        _ => None,
    };
    ctx.out.object(&Shown(evidence, pinned))
}

/// Whether the trunk's `reef-policy.toml` pins `key`'s passkey, at the
/// origin its touch ran at, for its identity (R3.43, #346), or why not;
/// `None` when there is no policy there, it does not load, or the daemon is
/// too old to say where the touch ran.
async fn pinned_at_trunk(
    ctx: &Ctx,
    scope: &scope::Scope,
    key: &json::SessionKey,
) -> Option<Pinned> {
    let passkey_origin = key.passkey_origin.clone()?;
    let read = ctx
        .call(ctx.client.read_file_to_end(ReadFileRequest {
            repo: scope.repo_id.clone(),
            revision: "trunk()".to_owned(),
            path: reef_policy::POLICY_PATH.to_owned(),
            ..ReadFileRequest::default()
        }))
        .await
        .ok()?;
    let policy = reef_policy::Policy::load(&read.content).ok()?;
    let unpinned = policy.unpinned(&reef_policy::input::Key {
        identity: key.identity.clone(),
        identity_id: key.identity_id.clone(),
        passkey: key
            .passkey
            .as_ref()
            .map(|passkey| passkey.fingerprint.clone())
            .unwrap_or_default(),
        passkey_origin,
        ..reef_policy::input::Key::default()
    });
    Some(unpinned.map_or(Ok(()), Err))
}

fn short(id: &str) -> &str {
    id.get(..ID_WIDTH).unwrap_or(id)
}

/// How long a check ran, as text: `850ms`, `72s`, `3m`.
fn duration_text(ms: Option<u64>) -> String {
    match ms {
        None => "-".to_owned(),
        Some(ms) if ms < 1000 => format!("{ms}ms"),
        Some(ms) => span(i64::try_from(ms).unwrap_or(i64::MAX)),
    }
}

/// One evidence object as a line of text.
fn line(evidence: &Evidence, by_change: bool) -> String {
    let mut words = vec![
        short(&evidence.id).to_owned(),
        evidence.kind.clone(),
        evidence.result.clone().unwrap_or_else(|| "-".into()),
    ];
    if let Some(target) = &evidence.target {
        words.push(target.clone());
    }
    words.push(signer_word(evidence));
    words.push(duration_text(evidence.duration_ms));
    let added = evidence
        .added_at
        .as_deref()
        .and_then(|at| humantime::parse_rfc3339(at).ok())
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|since| i64::try_from(since.as_millis()).ok());
    words.push(added.map_or_else(
        || "-".into(),
        |at| format!("added {} ago", span(now_ms() - at)),
    ));
    if by_change && !evidence.current {
        words.push("(not current)".into());
    }
    if evidence.signature.as_deref() != Some("valid") {
        words.push("(signature invalid)".into());
    }
    words.join(" ")
}

/// Who signed, as a list line says it: `alice:agent` for a bound key,
/// with its status when it is not bound and not unbound; else `key <id>`.
fn signer_word(evidence: &Evidence) -> String {
    let identity = evidence.identity.as_ref();
    let status = identity.and_then(|identity| identity.status.as_deref());
    match identity.and_then(|identity| identity.key.as_ref()) {
        Some(key) => {
            let bound = format!("{}:{}", key.identity, key.actor.as_deref().unwrap_or("-"));
            match status.filter(|status| *status != "bound") {
                Some(status) => format!("{bound} ({status})"),
                None => bound,
            }
        }
        None => format!("key {} (unbound)", short(&evidence.key_id)),
    }
}

/// The `identity:` line of `show`: whom the key is bound to and its status
/// when the daemon first saw the object.
fn identity_line(evidence: &Evidence, pinned: Option<Pinned>) -> String {
    use std::fmt::Write as _;
    let Some(identity) = &evidence.identity else {
        return "-".to_owned();
    };
    let Some(key) = &identity.key else {
        return format!("unbound key {}", short(&evidence.key_id));
    };
    let actor = key.actor.as_deref().unwrap_or("-");
    let mut who = format!(
        "{} ({}) as {actor}",
        key.identity,
        key.identity_kind.as_deref().unwrap_or("-")
    );
    if let Some(agent) = &key.agent {
        let _ = write!(who, " {agent:?}");
    }
    let date = |at: Option<&str>| {
        at.map_or_else(
            || "-".to_owned(),
            |at| at.get(..16).unwrap_or(at).replace('T', " "),
        )
    };
    let revocation = key.revocation.as_ref();
    let revoked = |revocation: &json::Revocation| {
        let from = revocation.invalid_from.as_deref().unwrap_or("-");
        match &revocation.reason {
            Some(reason) => format!("revoked from {from} ({reason})"),
            None => format!("revoked from {from}"),
        }
    };
    match identity.status.as_deref() {
        Some("bound") => {
            let certified = match &key.sigstore {
                // R3.42: keyless, certified by Fulcio for an OIDC identity.
                Some(sigstore) => format!(
                    "keyless: {} {}, rekor #{}",
                    sigstore.oidc_issuer, sigstore.oidc_subject, sigstore.log_index
                ),
                None => format!(
                    "certified by {} (this daemon)",
                    short(&key.authority_key_id)
                ),
            };
            let mut line = format!(
                "{who}, session {}, presence {}, {certified}",
                key.session_id,
                super::identity::presence_text(key, pinned),
            );
            if let Some(revocation) = revocation {
                let _ = write!(
                    line,
                    " (key revoked later, {})",
                    revocation.revoked_at.as_deref().unwrap_or("-")
                );
            }
            line
        }
        Some("expired") => format!(
            "{who}, expired (added {}, key valid until {})",
            date(identity.witnessed_at.as_deref()),
            date(key.not_after.as_deref())
        ),
        Some("revoked") => format!(
            "{who}, {}",
            revocation.map_or_else(|| "revoked".to_owned(), revoked)
        ),
        _ => format!("{who}, invalid certificate"),
    }
}

/// `evidence list`'s objects: a JSON array, one line each in text.
#[derive(Serialize)]
#[serde(transparent)]
struct Lines {
    items: Vec<Evidence>,
    #[serde(skip)]
    by_change: bool,
}

impl TextRender for Lines {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        for evidence in &self.items {
            writeln!(w, "{}", line(evidence, self.by_change))?;
        }
        Ok(())
    }
}

/// `evidence show`'s object, and in text whether the trunk's policy pins
/// the passkey of a `user_verified` key (`None` when not known).
#[derive(Serialize)]
#[serde(transparent)]
struct Shown(Evidence, #[serde(skip)] Option<Pinned>);

impl TextRender for Shown {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let e = &self.0;
        let or_dash = |value: Option<&str>| value.unwrap_or("-").to_owned();
        let mut pairs = vec![
            ("id", e.id.clone()),
            ("tree", e.tree_id.clone()),
            ("kind", e.kind.clone()),
            ("result", or_dash(e.result.as_deref())),
            ("target", or_dash(e.target.as_deref())),
            ("key", e.key_id.clone()),
            ("started", or_dash(e.started_at.as_deref())),
            ("finished", or_dash(e.finished_at.as_deref())),
            ("added", or_dash(e.added_at.as_deref())),
            ("added by", or_dash(e.added_by_agent.as_deref())),
            (
                "changes",
                if e.change_ids.is_empty() {
                    "-".to_owned()
                } else {
                    e.change_ids
                        .iter()
                        .map(|id| json::reverse_hex(id))
                        .collect::<Vec<_>>()
                        .join(" ")
                },
            ),
        ];
        for artifact in &e.artifacts {
            pairs.push(("artifact", artifact_line(artifact)));
        }
        pairs.extend(behavior_pairs(e));
        pairs.push(("signature", or_dash(e.signature.as_deref())));
        pairs.push(("identity", identity_line(e, self.1)));
        block(w, &pairs)?;
        if let Some(payload) = signed_payload(e) {
            // The payload exactly as signed: re-printing it through a JSON
            // value would reorder its keys.
            writeln!(w, "statement, as signed:")?;
            writeln!(w, "  {}", String::from_utf8_lossy(&payload))?;
        }
        writeln!(
            w,
            "A valid signature says this key signed the claim, and identity says whom the key answers to; policy decides whom to trust."
        )
    }
}

/// The media type of a behavioral diff's full report (R3.22).
const BEHAVIORAL_DIFF_MEDIA: &str = "application/vnd.reef.behavioral-diff+json";

/// A behavioral diff's lines in `show` (R3.22): the counts against its
/// base, each listed change, and where the rest are.
fn behavior_pairs(e: &Evidence) -> Vec<(&'static str, String)> {
    let Some(b) = &e.behavior else {
        return Vec::new();
    };
    let mut pairs = vec![(
        "behavior",
        format!(
            "against tree {}: {} newly failing, {} newly passing, {} newly skipped, {} added, {} removed, {} unchanged",
            short(&b.base_tree_id),
            b.newly_failing,
            b.newly_passing,
            b.newly_skipped,
            b.added,
            b.removed,
            b.unchanged
        ),
    )];
    let state = |s: &Option<String>| s.clone().unwrap_or_else(|| "-".to_owned());
    for change in &b.changes {
        pairs.push((
            "changed",
            format!(
                "{} -> {}  {}",
                state(&change.before),
                state(&change.after),
                change.test
            ),
        ));
    }
    let listed = u32::try_from(b.changes.len()).unwrap_or(u32::MAX);
    if b.changes_total > listed {
        let more = b.changes_total - listed;
        let report = e
            .artifacts
            .iter()
            .find(|a| a.media_type.as_deref() == Some(BEHAVIORAL_DIFF_MEDIA));
        pairs.push((
            "changed",
            match report {
                Some(report) => {
                    format!(
                        "… {more} more: reef evidence artifact read {}",
                        report.sha256
                    )
                }
                None => format!("… {more} more"),
            },
        ));
    }
    pairs
}

/// An evidence artifact as `show` prints it: `<name> sha256:<12> stored
/// <size>`, `collected <date>` or `absent`.
fn artifact_line(artifact: &EvidenceArtifact) -> String {
    let state = match artifact.state.as_deref() {
        Some("stored") => format!("stored {}", size(artifact.size)),
        Some("collected") => format!(
            "collected {}",
            artifact
                .collected_at
                .as_deref()
                .map_or("-", |at| at.get(..10).unwrap_or(at))
        ),
        Some(state) => state.to_owned(),
        None => "-".to_owned(),
    };
    format!(
        "{} sha256:{} {state}",
        artifact.name,
        short(&artifact.sha256)
    )
}

/// `evidence artifact upload`'s files: a JSON array; a line each in text.
#[derive(Serialize)]
#[serde(transparent)]
struct Uploaded(Vec<ArtifactUploaded>);

impl TextRender for Uploaded {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        for uploaded in &self.0 {
            writeln!(
                w,
                "{} {} {}",
                short(&uploaded.artifact.sha256),
                size(uploaded.artifact.size),
                if uploaded.created {
                    "stored"
                } else {
                    "already stored"
                }
            )?;
        }
        Ok(())
    }
}

/// `evidence artifact show`'s, and `read -o json`'s, record.
#[derive(Serialize)]
#[serde(transparent)]
struct ShownArtifact(json::Artifact);

impl TextRender for ShownArtifact {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let a = &self.0;
        let or_dash = |value: Option<&str>| value.unwrap_or("-").to_owned();
        let evidence = if a.evidence_ids.is_empty() {
            "-".to_owned()
        } else {
            let mut ids: Vec<&str> = a.evidence_ids.iter().map(|id| short(id)).collect();
            if usize::try_from(a.evidence_count).unwrap_or(usize::MAX) > ids.len() {
                ids.push("…");
            }
            format!("{} ({})", a.evidence_count, ids.join(" "))
        };
        block(
            w,
            &[
                ("sha256", a.sha256.clone()),
                ("state", or_dash(a.state.as_deref())),
                ("size", size(a.size)),
                ("stored", or_dash(a.stored_at.as_deref())),
                ("used", or_dash(a.used_at.as_deref())),
                ("collected", or_dash(a.collected_at.as_deref())),
                ("added by", or_dash(a.added_by_agent.as_deref())),
                ("evidence", evidence),
            ],
        )
    }
}

/// The envelope's payload bytes, as signed.
fn signed_payload(evidence: &Evidence) -> Option<Vec<u8>> {
    use base64::Engine as _;
    let payload = evidence.envelope.as_ref()?.get("payload")?.as_str()?;
    base64::engine::general_purpose::STANDARD
        .decode(payload)
        .ok()
}

/// `evidence add`'s result.
#[derive(Serialize)]
#[serde(transparent)]
struct Added(EvidenceAdded);

impl TextRender for Added {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let verb = if self.0.created {
            "added"
        } else {
            "already stored"
        };
        writeln!(w, "{verb} {}", line(&self.0.evidence, false))?;
        writeln!(w, "id: {}", self.0.evidence.id)
    }
}

/// `evidence key generate`'s key.
#[derive(Serialize)]
#[serde(transparent)]
struct GeneratedKey(EvidenceKey);

impl TextRender for GeneratedKey {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let key = &self.0;
        block(
            w,
            &[
                ("key id", key.key_id.clone()),
                ("private key", key.path.clone()),
                ("public key", key.public_key_path.clone()),
            ],
        )
    }
}

#[cfg(test)]
mod tests {
    use reef_api::v1;

    use super::*;

    #[test]
    fn public_keys_sit_beside_the_private_key() {
        assert_eq!(
            public_path(Path::new("/k/ci.pem")),
            PathBuf::from("/k/ci.pem.pub")
        );
    }

    // R3.01 review F9: a public key that cannot be written takes the
    // private key with it.
    #[test]
    fn a_failed_pair_leaves_no_private_key() {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("k.pem");
        let public = dir.path().join("missing").join("k.pem.pub");
        let error = write_pair(&private, &public, "private", "public").unwrap_err();
        assert!(matches!(error, CliError::Io { .. }), "{error}");
        assert!(!private.exists());
        // A private key that already exists is not this call's to remove.
        std::fs::write(&private, "theirs").unwrap();
        write_pair(&private, &dir.path().join("k2.pub"), "private", "public").unwrap_err();
        assert_eq!(std::fs::read_to_string(&private).unwrap(), "theirs");
        assert!(!dir.path().join("k2.pub").exists());
    }

    // R3.22: the counts, each listed change, and the report's command.
    #[test]
    fn evidence_show_prints_the_behavior() {
        let change = |test: &str, before, after| v1::EvidenceTestChange {
            test: test.to_owned(),
            before: before as i32,
            after: after as i32,
        };
        let report = "f".repeat(64);
        let evidence = Evidence::from(&v1::Evidence {
            kind: "behavioral-diff".to_owned(),
            artifacts: vec![v1::EvidenceArtifact {
                name: "behavioral-diff.json".to_owned(),
                sha256: report.clone(),
                media_type: BEHAVIORAL_DIFF_MEDIA.to_owned(),
                ..v1::EvidenceArtifact::default()
            }],
            behavior: Some(v1::EvidenceBehavior {
                base_tree_id: "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_owned(),
                tests: 414,
                base_tests: 412,
                newly_failing: 1,
                newly_passing: 1,
                added: 3,
                removed: 1,
                unchanged: 409,
                changes: vec![
                    change("a::fails", v1::TestOutcome::Pass, v1::TestOutcome::Fail),
                    change("a::gone", v1::TestOutcome::Pass, v1::TestOutcome::Absent),
                ],
                changes_total: 6,
                ..v1::EvidenceBehavior::default()
            }),
            ..v1::Evidence::default()
        });
        let pairs = behavior_pairs(&evidence);
        let lines: Vec<String> = pairs.iter().map(|(k, v)| format!("{k}: {v}")).collect();
        assert_eq!(
            lines,
            [
                format!(
                    "behavior: against tree {}: 1 newly failing, 1 newly passing, 0 newly skipped, 3 added, 1 removed, 409 unchanged",
                    short("4b825dc642cb6eb9a060e54bf8d69288fbee4904")
                ),
                "changed: pass -> fail  a::fails".to_owned(),
                "changed: pass -> absent  a::gone".to_owned(),
                format!("changed: … 4 more: reef evidence artifact read {report}"),
            ]
        );
        let other = Evidence::from(&v1::Evidence::default());
        assert_eq!(behavior_pairs(&other), []);
    }

    #[test]
    fn durations_read_short() {
        assert_eq!(duration_text(Some(850)), "850ms");
        assert_eq!(duration_text(Some(72_000)), "1m");
        assert_eq!(duration_text(Some(9_000)), "9s");
        assert_eq!(duration_text(None), "-");
    }
}
