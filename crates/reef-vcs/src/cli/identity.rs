//! `reef identity` (R3.03, ADR 0057): operator identities, the daemon's
//! issuing authority, and the session keys it certifies.
//!
//! An identity is the person or CI pipeline a key answers to; agents are
//! the declared actor of a key, not identities. `session issue` generates a
//! key here, has the daemon certify it, and prints it: the private key is a
//! credential, printed only as JSON (`-o json`, or on a pipe), and Reef
//! keeps it nowhere. A certificate says which identity a key is bound to,
//! never that it should be trusted: policy decides that (R3.07).
//!
//! `oidc add|revoke` (R3.42, ADR 0066) set the exact OIDC issuer and
//! subject whose Sigstore keyless certificates an identity accepts, and
//! `session issue --keyless` gets a key certified by Fulcio instead of the
//! daemon, with an OIDC token from a file, `SIGSTORE_ID_TOKEN`, or GitHub
//! Actions; nothing here opens a browser (ADR 0025).

use std::io::{self, Write};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use reef_api::v1::{
    self, CreateIdentityRequest, ListPasskeysRequest, ListSessionKeysRequest, ResetPasskeysRequest,
    RevokeIdentityRequest, RevokeSessionKeysRequest, RotateAuthorityRequest,
    revoke_session_keys_request,
};
use reef_client::evidence::session::Actor;
use reef_client::json::{
    self, Authority, AuthorityRotated, Identity, OidcMatch, OidcMatchRevoked, Passkey,
    PasskeyRequest, PasskeysReset, SessionKey, SessionKeyIssued, WebSession, WebUiStatus,
};
use reef_client::keyless::{KeylessError, KeylessOptions};
use reef_client::{IssueError, brief};
use reef_error::{Advice, ErrorKind};
use serde::Serialize;

use super::advice::AdviceCtx;
use super::out::{Output, TextRender, TextRow, block};
use super::{CliError, Ctx};

/// Ids in text, by their first characters.
const ID_WIDTH: usize = 12;

/// `reef identity`.
#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    #[command(subcommand)]
    command: IdentityCommand,
}

#[derive(Debug, clap::Subcommand)]
enum IdentityCommand {
    /// Create an operator identity: a person, or a CI pipeline. Names are never reused.
    #[command(after_help = "Example: reef identity create ci-main --kind ci")]
    Create(CreateArgs),
    /// List operator identities (with --all, revoked ones too).
    #[command(visible_alias = "ls")]
    List {
        /// Also revoked identities.
        #[arg(long)]
        all: bool,
    },
    /// Show an identity; with no name, the default one socket requests use.
    #[command(after_help = "Example: reef identity show ci-main")]
    Show {
        /// Its name or id; the default identity when left out.
        #[arg(value_name = "NAME")]
        name: Option<String>,
    },
    /// Revoke an identity: no more keys, and its keys' signatures stop counting from --since.
    #[command(after_help = "Example: reef identity revoke alice --since-created --reason left")]
    Revoke(RevokeArgs),
    /// Issue, list, show and revoke session keys.
    #[command(subcommand)]
    Session(SessionCommand),
    /// Show or rotate the daemon's issuing authority key.
    #[command(subcommand)]
    Authority(AuthorityCommand),
    /// Add or revoke the OIDC issuers and subjects whose keyless (Sigstore) keys an identity accepts.
    #[command(subcommand)]
    Oidc(OidcCommand),
    /// List passkeys and the policy line that pins them; add one in the web UI; or reset an identity's.
    #[command(subcommand)]
    Passkey(PasskeyCommand),
}

#[derive(Debug, clap::Subcommand)]
enum PasskeyCommand {
    /// List passkeys, and the `[passkeys]` lines that pin them in a reef-policy.toml.
    #[command(
        visible_alias = "ls",
        after_help = "Example: reef identity passkey list alice"
    )]
    List {
        /// Only this identity's, by name or id.
        #[arg(value_name = "IDENTITY")]
        identity: Option<String>,
        /// Also removed passkeys.
        #[arg(long)]
        all: bool,
    },
    /// Open the web UI's Passkeys page, where a browser registers a passkey.
    #[command(after_help = "Example: reef identity passkey add --print-url")]
    Add {
        /// Print the page's URL (a credential) instead of opening a browser.
        #[arg(long)]
        print_url: bool,
    },
    /// Approve, or decline, a passkey a paired phone asked to add, when the identity has none on this machine.
    #[command(
        after_help = "Example: reef identity passkey approve pkr_0123456789abcdef --code 284602\n`reef identity passkey list` shows the phones waiting; approve only with the digits the phone shows."
    )]
    Approve {
        /// The request's id, as the phone, `passkey list` and the web UI's Passkeys page show it.
        #[arg(value_name = "REQUEST")]
        id: String,
        /// The six digits the phone shows; required to approve.
        #[arg(long, value_name = "DIGITS")]
        code: Option<String>,
        /// Decline it instead.
        #[arg(long, conflicts_with = "code")]
        decline: bool,
    },
    /// Remove all of an identity's passkeys and revoke the unexpired keys any of its passkeys approved.
    #[command(after_help = "Example: reef identity passkey reset alice --reason lost-laptop")]
    Reset {
        /// The identity's name or id.
        #[arg(value_name = "IDENTITY")]
        identity: String,
        /// Why, recorded with each removal.
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
    },
}

#[derive(Debug, clap::Subcommand)]
enum OidcCommand {
    /// Let an identity accept keyless keys Fulcio certified for this exact OIDC issuer and subject.
    #[command(
        after_help = "Example: reef identity oidc add ci-main --issuer https://token.actions.githubusercontent.com --subject https://github.com/OWNER/REPO/.github/workflows/ci.yml@refs/heads/main"
    )]
    Add {
        /// The identity's name or id.
        #[arg(value_name = "IDENTITY")]
        identity: String,
        /// The OIDC issuer, exactly as the certificate names it (an https:// URL).
        #[arg(long, value_name = "URL")]
        issuer: String,
        /// The certificate's subject, exactly: an email, or a workflow URI.
        #[arg(long, value_name = "TEXT")]
        subject: String,
    },
    /// Revoke a match: keys bound through it stop counting from --since.
    #[command(
        after_help = "Example: reef identity oidc revoke oidc_41c9e07ab2d35f18 --reason moved"
    )]
    Revoke {
        /// The match's id (`reef identity show` lists them).
        #[arg(value_name = "ID")]
        id: String,
        /// Signatures stop counting from this time (RFC 3339, or a duration ago such as 2h); now by default.
        #[arg(long, value_name = "TIME", value_parser = super::history::when)]
        since: Option<SystemTime>,
        /// From the match's creation: everything its keys signed reads revoked.
        #[arg(long, conflicts_with = "since")]
        since_created: bool,
        /// Why, recorded with the revocation.
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
    },
}

/// `reef identity create`.
#[derive(Debug, clap::Args)]
struct CreateArgs {
    /// Its name: lowercase letters, digits, '.', '_' and '-', at most 63.
    #[arg(value_name = "NAME")]
    name: String,
    /// What it is: person (a human operator) or ci (a pipeline, keyed only through a linked remote token).
    #[arg(long, value_parser = ["person", "ci"])]
    kind: String,
    /// A name to display, unverified.
    #[arg(long, value_name = "TEXT")]
    display_name: Option<String>,
    /// An email to display, checked for its form only.
    #[arg(long, value_name = "ADDR")]
    email: Option<String>,
    /// An OIDC issuer and subject whose keyless (Sigstore) keys it accepts; repeatable.
    #[arg(long, value_name = "ISSUER=SUBJECT", value_parser = oidc_spec)]
    oidc: Vec<(String, String)>,
}

/// `ISSUER=SUBJECT`, split at the first `=`.
fn oidc_spec(text: &str) -> Result<(String, String), String> {
    text.split_once('=')
        .filter(|(issuer, subject)| !issuer.is_empty() && !subject.is_empty())
        .map(|(issuer, subject)| (issuer.to_owned(), subject.to_owned()))
        .ok_or_else(|| "expected ISSUER=SUBJECT".to_owned())
}

/// `reef identity revoke`.
#[derive(Debug, clap::Args)]
struct RevokeArgs {
    /// Its name or id.
    #[arg(value_name = "NAME")]
    name: String,
    /// Its keys' signatures stop counting from this time (RFC 3339, or a duration ago such as 2h); now by default.
    #[arg(long, value_name = "TIME", value_parser = super::history::when)]
    since: Option<SystemTime>,
    /// From its creation: everything its keys signed reads revoked (a compromise).
    #[arg(long, conflicts_with = "since")]
    since_created: bool,
    /// Why, recorded with the revocation.
    #[arg(long, value_name = "TEXT")]
    reason: Option<String>,
}

#[derive(Debug, clap::Subcommand)]
enum SessionCommand {
    /// Issue a session key; with -o json (or on a pipe) its private key, a credential, printed once.
    #[command(after_help = "Example: reef identity session issue --actor executor -o json")]
    Issue(IssueArgs),
    /// List session keys: live ones, or with --all expired and revoked ones too.
    #[command(visible_alias = "ls")]
    List {
        /// Only this identity's keys.
        #[arg(long, value_name = "NAME")]
        identity: Option<String>,
        /// Only this session's keys.
        #[arg(long, value_name = "ID")]
        session: Option<String>,
        /// Also expired and revoked keys.
        #[arg(long)]
        all: bool,
        /// Only keys certified by this issuer: reef-daemon, or sigstore (keyless).
        #[arg(long, value_parser = ["reef-daemon", "sigstore"])]
        issuer: Option<String>,
    },
    /// Show a session key and what its certificate binds it to.
    #[command(after_help = "Example: reef identity session show 9c41")]
    Show {
        /// Its key id, or a unique prefix of at least 4 hex digits.
        #[arg(value_name = "KEY_ID")]
        key_id: String,
    },
    /// Revoke a key, or every key of a session: signatures stop counting from --since.
    #[command(
        after_help = "Example: reef identity session revoke --session ses_41c9e07ab2d35f18 --since-issued"
    )]
    Revoke(SessionRevokeArgs),
}

/// `reef identity session issue`.
#[derive(Debug, clap::Args)]
struct IssueArgs {
    /// The identity; the default one when left out (through a remote daemon, the token's).
    #[arg(long, value_name = "NAME")]
    identity: Option<String>,
    /// What the key is for: agent, executor, or human (declared, not verified). Agent by default.
    #[arg(long, value_parser = ["agent", "executor", "human"], default_value = "agent")]
    actor: String,
    /// How long it is valid, such as 30m; the daemon's `[session_keys] lifetime` by default.
    #[arg(long, value_name = "DURATION", value_parser = humantime::parse_duration)]
    lifetime: Option<Duration>,
    /// Renew: a new key in this session, with its identity and actor.
    #[arg(long, value_name = "ID")]
    session: Option<String>,
    /// Keyless: Sigstore's Fulcio certifies the key against an OIDC token, and its identity is whichever accepts the token's issuer and subject.
    #[arg(long, conflicts_with_all = ["identity", "lifetime"])]
    keyless: bool,
    /// With --keyless, the OIDC token's file (0600); else `SIGSTORE_ID_TOKEN` or GitHub Actions' token.
    #[arg(long, value_name = "PATH", requires = "keyless", conflicts_with_all = ["identity", "lifetime"])]
    oidc_token_file: Option<PathBuf>,
}

/// `reef identity session revoke`.
#[derive(Debug, clap::Args)]
struct SessionRevokeArgs {
    /// The key id, or a unique prefix of at least 4 hex digits.
    #[arg(value_name = "KEY_ID", conflicts_with = "session")]
    key_id: Option<String>,
    /// Every key of this session, which then cannot be renewed.
    #[arg(long, value_name = "ID")]
    session: Option<String>,
    /// Signatures stop counting from this time (RFC 3339, or a duration ago such as 2h); now by default.
    #[arg(long, value_name = "TIME", value_parser = super::history::when)]
    since: Option<SystemTime>,
    /// From the key's issue (or the session's start): everything it signed reads revoked.
    #[arg(long, conflicts_with = "since")]
    since_issued: bool,
    /// Why, recorded with the revocation.
    #[arg(long, value_name = "TEXT")]
    reason: Option<String>,
}

#[derive(Debug, clap::Subcommand)]
enum AuthorityCommand {
    /// Show the daemon's authority key, PEM, to pin; then the retired ones.
    Show,
    /// Retire the authority key and make a new one; with --revoke, its certificates stop counting.
    #[command(
        after_help = "Example: reef identity authority rotate --revoke --since 2026-11-03T00:00:00Z"
    )]
    Rotate {
        /// Also revoke the retired key: everything it issued reads revoked, from its creation unless --since.
        #[arg(long)]
        revoke: bool,
        /// With --revoke: its certificates stop counting from this time.
        #[arg(long, value_name = "TIME", value_parser = super::history::when, requires = "revoke")]
        since: Option<SystemTime>,
        /// Why, recorded with the revocation.
        #[arg(long, value_name = "TEXT", requires = "revoke")]
        reason: Option<String>,
    },
    /// Revoke a retired authority key: its certificates stop counting from --since.
    #[command(
        after_help = "Example: reef identity authority revoke 3fa9 --since-created --reason restored"
    )]
    Revoke {
        /// Its key id, or a unique prefix of at least 4 hex digits.
        #[arg(value_name = "KEY_ID")]
        key_id: String,
        /// Its certificates stop counting from this time (RFC 3339, or a duration ago); now by default.
        #[arg(long, value_name = "TIME", value_parser = super::history::when)]
        since: Option<SystemTime>,
        /// From its creation: everything it issued reads revoked.
        #[arg(long, conflicts_with = "since")]
        since_created: bool,
        /// Why, recorded with the revocation.
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
    },
}

/// `at` as a protobuf timestamp.
fn timestamp(at: SystemTime) -> prost_types::Timestamp {
    prost_types::Timestamp::from(at)
}

fn short(id: &str) -> &str {
    id.get(..ID_WIDTH).unwrap_or(id)
}

/// The actor `name` stands for.
fn actor(name: &str) -> Actor {
    Actor::parse(name).unwrap_or(Actor::Agent)
}

impl Args {
    /// Whether the command calls an ADMIN method (create, revoke, session
    /// revoke, authority rotate), which a remote daemon never serves.
    pub(crate) fn is_admin(&self) -> bool {
        matches!(
            self.command,
            IdentityCommand::Create(_)
                | IdentityCommand::Revoke(_)
                | IdentityCommand::Session(SessionCommand::Revoke(_))
                | IdentityCommand::Authority(
                    AuthorityCommand::Rotate { .. } | AuthorityCommand::Revoke { .. }
                )
                | IdentityCommand::Oidc(_)
                | IdentityCommand::Passkey(PasskeyCommand::Reset { .. })
        )
    }
}

/// A session key generated here and certified by the daemon, within the
/// RPC deadline: what `session issue` prints and `evidence add` signs with.
pub(crate) async fn issue_key(
    ctx: &Ctx,
    identity: &str,
    actor: Actor,
    lifetime: Option<Duration>,
    session: &str,
) -> Result<reef_client::SessionKey, CliError> {
    let issuing = ctx
        .client
        .issue_session_key(identity, actor, lifetime, session);
    match tokio::time::timeout(ctx.timeout, issuing).await {
        Ok(Ok(issued)) => Ok(issued),
        Ok(Err(IssueError::Client(error))) => Err(CliError::Daemon(error)),
        Ok(Err(error)) => Err(CliError::Refused {
            kind: ErrorKind::Internal,
            message: error.to_string(),
            advice: Some(Advice::hint("Run it again.")),
        }),
        Err(_) => Err(CliError::Timeout { after: ctx.timeout }),
    }
}

/// A keyless session key (R3.42): certified by Fulcio against an OIDC token
/// and registered with the daemon. Fulcio and Rekor are the public-good
/// instances unless `REEF_SIGSTORE_FULCIO_URL` and `_REKOR_URL` say
/// otherwise; each request has its own 30-second timeout.
pub(crate) async fn keyless_key(
    ctx: &Ctx,
    actor: Actor,
    session: &str,
    token_file: Option<PathBuf>,
) -> Result<reef_client::SessionKey, CliError> {
    let options = KeylessOptions {
        token_file,
        ..KeylessOptions::from_env()
    };
    let var = |name: &str| std::env::var(name).ok();
    match ctx
        .client
        .issue_keyless_session_key(actor, session, &options, &var)
        .await
    {
        Ok(issued) => Ok(issued),
        Err(KeylessError::Client(error)) => Err(CliError::Daemon(error)),
        Err(
            error @ (KeylessError::NoToken
            | KeylessError::TokenFile { .. }
            | KeylessError::Token(_)),
        ) => Err(CliError::Refused {
            kind: ErrorKind::InvalidArgument,
            message: error.to_string(),
            advice: Some(Advice::hint(
                "Give --oidc-token-file PATH (mode 0600) with an OIDC token for audience sigstore, set SIGSTORE_ID_TOKEN, or run in GitHub Actions with `permissions: id-token: write`.",
            )),
        }),
        Err(error) => Err(CliError::Refused {
            kind: ErrorKind::Unavailable,
            message: error.to_string(),
            advice: Some(Advice::hint(
                "Check that Fulcio and Rekor are reachable (REEF_SIGSTORE_FULCIO_URL, REEF_SIGSTORE_REKOR_URL), then run it again.",
            )),
        }),
    }
}

/// Whether a policy pins a key's passkey at the origin its touch ran at, or
/// why not (R3.43, #346).
pub(crate) type Pinned = Result<(), reef_policy::Unpinned>;

/// A key's presence as text: `none (not verified)`, or for a passkey's
/// approval `user_verified (passkey "<label>" at <origin>, pinned here)`,
/// `(..., not pinned by this repository's policy)`, `(..., an origin this
/// repository's policy does not pin)`, or without `pinned` known, the
/// passkey and the origin alone.
pub(crate) fn presence_text(key: &SessionKey, pinned: Option<Pinned>) -> String {
    let presence = key.presence.as_deref().unwrap_or("-");
    if presence != "user_verified" {
        return format!("{presence} (not verified)");
    }
    let passkey = key.passkey.as_ref().map_or_else(String::new, |passkey| {
        if passkey.label.is_empty() {
            format!("passkey {}", short(&passkey.fingerprint))
        } else {
            format!("passkey {:?}", passkey.label)
        }
    });
    let passkey = match &key.passkey_origin {
        Some(origin) => format!("{passkey} at {origin}"),
        None => passkey,
    };
    match pinned {
        Some(Ok(())) => format!("{presence} ({passkey}, pinned here)"),
        Some(Err(reef_policy::Unpinned::Passkey)) => {
            format!("{presence} ({passkey}, not pinned by this repository's policy)")
        }
        Some(Err(reef_policy::Unpinned::Origin)) => {
            format!("{presence} ({passkey}, an origin this repository's policy does not pin)")
        }
        None => format!("{presence} ({passkey})"),
    }
}

/// Runs `reef identity`.
pub(crate) async fn run(ctx: &Ctx, args: Args) -> Result<(), CliError> {
    let advice = AdviceCtx::unscoped();
    let refine = |error: CliError| advice.refine(error);
    match args.command {
        IdentityCommand::Create(args) => {
            let kind = if args.kind == "ci" {
                v1::IdentityKind::Ci
            } else {
                v1::IdentityKind::Person
            };
            let response = ctx
                .call(
                    ctx.client.create_identity(CreateIdentityRequest {
                        name: args.name,
                        kind: kind.into(),
                        display_name: args.display_name.unwrap_or_default(),
                        email: args.email.unwrap_or_default(),
                        oidc: args
                            .oidc
                            .into_iter()
                            .map(|(issuer, subject)| v1::OidcMatchSpec { issuer, subject })
                            .collect(),
                    }),
                )
                .await
                .map_err(refine)?;
            let identity = Identity::from(&response.identity.unwrap_or_default());
            ctx.out
                .object_with(&Shown(identity), |shown| brief::Identity::from(&shown.0))
        }
        IdentityCommand::List { all } => {
            let identities = ctx
                .call(ctx.client.list_identities_all(all))
                .await
                .map_err(refine)?;
            let listed: Vec<Identity> = identities.iter().map(Identity::from).collect();
            ctx.out.list_with(&listed, |listed| {
                listed.iter().map(brief::Identity::from).collect::<Vec<_>>()
            })
        }
        IdentityCommand::Show { name } => {
            let response = ctx
                .call(ctx.client.get_identity(name.as_deref().unwrap_or_default()))
                .await
                .map_err(refine)?;
            let identity = Identity::from(&response.identity.unwrap_or_default());
            ctx.out
                .object_with(&Shown(identity), |shown| brief::Identity::from(&shown.0))
        }
        IdentityCommand::Revoke(args) => {
            let response = ctx
                .call(ctx.client.revoke_identity(RevokeIdentityRequest {
                    name: args.name,
                    invalid_from: args.since.map(timestamp),
                    since_created: args.since_created,
                    reason: args.reason.unwrap_or_default(),
                }))
                .await
                .map_err(refine)?;
            let identity = Identity::from(&response.identity.unwrap_or_default());
            ctx.out.object_with(&RevokedIdentity(identity), |revoked| {
                brief::Identity::from(&revoked.0)
            })
        }
        IdentityCommand::Session(command) => session(ctx, command, &advice).await,
        IdentityCommand::Authority(command) => authority(ctx, command, &advice).await,
        IdentityCommand::Oidc(command) => oidc(ctx, command, &advice).await,
        IdentityCommand::Passkey(command) => passkey(ctx, command, &advice).await,
    }
}

async fn passkey(ctx: &Ctx, command: PasskeyCommand, advice: &AdviceCtx) -> Result<(), CliError> {
    let refine = |error: CliError| advice.refine(error);
    match command {
        PasskeyCommand::List { identity, all } => {
            let mut request = ListPasskeysRequest {
                identity: identity.unwrap_or_default(),
                include_removed: all,
                ..ListPasskeysRequest::default()
            };
            let mut listed = Vec::new();
            loop {
                let page = ctx
                    .call(ctx.client.list_passkeys(request.clone()))
                    .await
                    .map_err(refine)?;
                listed.extend(page.passkeys.iter().map(Passkey::from));
                if page.next_page_token.is_empty() {
                    break;
                }
                request.page_token = page.next_page_token;
            }
            if ctx.out.mode() == Output::Text {
                let web_ui = ctx.call(ctx.client.daemon_status(true)).await?.web_ui;
                // The phones waiting (R3.40), for an approval with no browser.
                let waiting = ctx
                    .call(
                        ctx.client
                            .list_passkey_requests(v1::ListPasskeyRequestsRequest::default()),
                    )
                    .await
                    .map(|listed| listed.requests.iter().map(PasskeyRequest::from).collect())
                    .unwrap_or_default();
                ctx.out.object(&Passkeys {
                    items: listed,
                    web_ui: web_ui.as_ref().map(WebUiStatus::from),
                    waiting,
                })
            } else {
                ctx.out.list(&listed)
            }
        }
        PasskeyCommand::Add { print_url } => {
            let print = print_url || super::ui::no_browser_here().is_some();
            let response = ctx
                .call(ctx.client.create_web_session(!print, "/passkeys"))
                .await
                .map_err(refine)?;
            let launch = PathBuf::from(&response.launch_path);
            let opened = !print
                && tokio::task::spawn_blocking(move || super::ui::open(&launch))
                    .await
                    .unwrap_or(false);
            if !opened {
                ctx.out.note(
                    "This URL is a credential: anyone with it can use the web UI until the daemon stops.",
                );
            }
            let shown = WebSession {
                url: format!("{}passkeys", response.url),
                launch_path: (!response.launch_path.is_empty()).then_some(response.launch_path),
                opened,
                session_url: (!opened).then_some(response.session_url),
            };
            ctx.out.object(&OpenedPasskeys(shown))
        }
        PasskeyCommand::Approve { id, code, decline } => {
            approve(ctx, id, code, decline, advice).await
        }
        PasskeyCommand::Reset { identity, reason } => {
            let response = ctx
                .call(ctx.client.reset_passkeys(ResetPasskeysRequest {
                    identity,
                    reason: reason.unwrap_or_default(),
                }))
                .await
                .map_err(refine)?;
            let reset = PasskeysReset {
                removed: response.removed.iter().map(Passkey::from).collect(),
                revoked_key_ids: response.revoked_key_ids,
            };
            if let Some(note) = reset_note(reset.removed.len(), reset.revoked_key_ids.len()) {
                ctx.out.note(&note);
            }
            ctx.out.object(&Reset(reset))
        }
    }
}

/// `passkey approve`: a phone's passkey request approved with the digits the
/// phone shows, or declined (R3.40).
async fn approve(
    ctx: &Ctx,
    id: String,
    code: Option<String>,
    decline: bool,
    advice: &AdviceCtx,
) -> Result<(), CliError> {
    let refine = |error: CliError| advice.refine(error);
    if code.is_none() && !decline {
        return Err(CliError::Refused {
            kind: ErrorKind::InvalidArgument,
            message: "approving a phone's passkey needs the digits it shows".to_owned(),
            advice: Some(Advice::hint(format!(
                "Run reef identity passkey approve {id} --code <the phone's six digits>, or --decline it."
            ))),
        });
    }
    if let Some(code) = code {
        let typed: String = code.chars().filter(char::is_ascii_digit).collect();
        let asked = ctx
            .call(
                ctx.client
                    .get_passkey_request(v1::GetPasskeyRequestRequest {
                        id: id.clone(),
                        wait: None,
                    }),
            )
            .await
            .map_err(refine)?
            .request
            .ok_or_else(|| super::repo::missing("request"))?;
        if typed != asked.code {
            return Err(CliError::Refused {
                kind: ErrorKind::InvalidArgument,
                message: format!(
                    "{id} is {}'s passkey at {}, and its digits are not {code}",
                    asked.device, asked.origin
                ),
                advice: Some(Advice::hint(format!(
                    "Approve only the request whose digits the phone shows. If you did not add a passkey on {}, decline it: reef identity passkey approve {id} --decline",
                    asked.device
                ))),
            });
        }
    }
    let resolution = if decline {
        v1::resolve_passkey_request_request::Resolution::Decline(String::new())
    } else {
        v1::resolve_passkey_request_request::Resolution::Confirm(true)
    };
    let response = ctx
        .call(
            ctx.client
                .resolve_passkey_request(v1::ResolvePasskeyRequestRequest {
                    id,
                    resolution: Some(resolution),
                }),
        )
        .await
        .map_err(refine)?;
    let request = response
        .request
        .as_ref()
        .map(PasskeyRequest::from)
        .ok_or_else(|| super::repo::missing("request"))?;
    ctx.out.object(&Approved(request))
}

async fn oidc(ctx: &Ctx, command: OidcCommand, advice: &AdviceCtx) -> Result<(), CliError> {
    let refine = |error: CliError| advice.refine(error);
    match command {
        OidcCommand::Add {
            identity,
            issuer,
            subject,
        } => {
            let response = ctx
                .call(ctx.client.add_oidc_match(&identity, &issuer, &subject))
                .await
                .map_err(refine)?;
            let shown = OidcMatch::from(&response.r#match.unwrap_or_default());
            ctx.out.object(&AddedMatch(shown))
        }
        OidcCommand::Revoke {
            id,
            since,
            since_created,
            reason,
        } => {
            let response = ctx
                .call(ctx.client.revoke_oidc_match(v1::RevokeOidcMatchRequest {
                    id,
                    invalid_from: since.map(timestamp),
                    since_created,
                    reason: reason.unwrap_or_default(),
                }))
                .await
                .map_err(refine)?;
            let shown = OidcMatchRevoked {
                matched: OidcMatch::from(&response.r#match.unwrap_or_default()),
                key_ids: response.key_ids,
            };
            ctx.out.object(&RevokedMatch(shown))
        }
    }
}

/// `identity oidc add`'s match.
#[derive(Serialize)]
#[serde(transparent)]
struct AddedMatch(OidcMatch);

impl TextRender for AddedMatch {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let m = &self.0;
        writeln!(w, "match {}: {} {}", m.id, m.issuer, m.subject)
    }
}

/// `identity oidc revoke`'s match and the keys it covers.
#[derive(Serialize)]
#[serde(transparent)]
struct RevokedMatch(OidcMatchRevoked);

impl TextRender for RevokedMatch {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let m = &self.0.matched;
        let from = m
            .revocation
            .as_ref()
            .map_or_else(|| "-".to_owned(), revocation_text);
        writeln!(
            w,
            "revoked match {} ({} {}), {from}; {} keys bound through it",
            m.id,
            m.issuer,
            m.subject,
            self.0.key_ids.len()
        )
    }
}

#[expect(clippy::too_many_lines, reason = "one arm per command")]
async fn session(ctx: &Ctx, command: SessionCommand, advice: &AdviceCtx) -> Result<(), CliError> {
    let refine = |error: CliError| advice.refine(error);
    match command {
        SessionCommand::Issue(args) => {
            // A key whose private half cannot be printed is a key wasted:
            // refused before anything is certified.
            if !ctx.out.is_json() {
                return Err(CliError::Refused {
                    kind: ErrorKind::InvalidArgument,
                    message: "`identity session issue` prints its private key only as JSON".into(),
                    advice: Some(Advice::hint(
                        "Run it with -o json (or on a pipe) to receive the key, a credential printed once.",
                    )),
                });
            }
            let issued = if args.keyless {
                keyless_key(
                    ctx,
                    actor(&args.actor),
                    args.session.as_deref().unwrap_or_default(),
                    args.oidc_token_file,
                )
                .await
            } else {
                issue_key(
                    ctx,
                    args.identity.as_deref().unwrap_or_default(),
                    actor(&args.actor),
                    args.lifetime,
                    args.session.as_deref().unwrap_or_default(),
                )
                .await
            }
            .map_err(refine)?;
            let certificate =
                serde_json::from_slice(&issued.certificate).unwrap_or(serde_json::Value::Null);
            let shown = SessionKeyIssued {
                key: SessionKey::from(&issued.record),
                private_key: issued.private_key_pem.as_str().to_owned(),
                certificate,
            };
            ctx.out.object(&Issued(shown))
        }
        SessionCommand::List {
            identity,
            session,
            all,
            issuer,
        } => {
            let issuer_kind = match issuer.as_deref() {
                Some("sigstore") => v1::IssuerKind::Sigstore,
                Some(_) => v1::IssuerKind::ReefDaemon,
                None => v1::IssuerKind::Unspecified,
            };
            let keys = ctx
                .call(ctx.client.list_session_keys_all(ListSessionKeysRequest {
                    identity: identity.unwrap_or_default(),
                    session_id: session.unwrap_or_default(),
                    include_ended: all,
                    issuer_kind: issuer_kind.into(),
                    ..ListSessionKeysRequest::default()
                }))
                .await
                .map_err(refine)?;
            let listed: Vec<SessionKey> = keys.iter().map(SessionKey::from).collect();
            ctx.out.list_with(&listed, |listed| {
                listed
                    .iter()
                    .map(brief::SessionKey::from)
                    .collect::<Vec<_>>()
            })
        }
        SessionCommand::Show { key_id } => {
            let response = ctx
                .call(ctx.client.get_session_key(&key_id))
                .await
                .map_err(refine)?;
            let key = SessionKey::from(&response.key.unwrap_or_default());
            ctx.out
                .object_with(&ShownKey(key), |shown| brief::SessionKey::from(&shown.0))
        }
        SessionCommand::Revoke(args) => {
            let target = match (args.key_id, args.session) {
                (Some(key_id), _) => revoke_session_keys_request::Target::KeyId(key_id),
                (None, Some(session)) => revoke_session_keys_request::Target::SessionId(session),
                (None, None) => {
                    return Err(CliError::Usage(
                        "name a key id, or a session with --session".into(),
                    ));
                }
            };
            let response = ctx
                .call(ctx.client.revoke_session_keys(RevokeSessionKeysRequest {
                    target: Some(target),
                    invalid_from: args.since.map(timestamp),
                    since_issued: args.since_issued,
                    reason: args.reason.unwrap_or_default(),
                }))
                .await
                .map_err(refine)?;
            let keys: Vec<SessionKey> = response.keys.iter().map(SessionKey::from).collect();
            ctx.out.object_with(&RevokedKeys(keys), |revoked| {
                revoked
                    .0
                    .iter()
                    .map(brief::SessionKey::from)
                    .collect::<Vec<_>>()
            })
        }
    }
}

async fn authority(
    ctx: &Ctx,
    command: AuthorityCommand,
    advice: &AdviceCtx,
) -> Result<(), CliError> {
    let refine = |error: CliError| advice.refine(error);
    match command {
        AuthorityCommand::Show => {
            let authorities = ctx
                .call(ctx.client.list_authorities_all())
                .await
                .map_err(refine)?;
            let shown: Vec<Authority> = authorities.iter().map(Authority::from).collect();
            ctx.out.object(&Authorities(shown))
        }
        AuthorityCommand::Rotate {
            revoke,
            since,
            reason,
        } => {
            let response = ctx
                .call(ctx.client.rotate_authority(RotateAuthorityRequest {
                    revoke,
                    invalid_from: since.map(timestamp),
                    reason: reason.unwrap_or_default(),
                }))
                .await
                .map_err(refine)?;
            let rotated = AuthorityRotated {
                retired: Authority::from(&response.retired.unwrap_or_default()),
                current: Authority::from(&response.current.unwrap_or_default()),
            };
            ctx.out.object(&Rotated(rotated))
        }
        AuthorityCommand::Revoke {
            key_id,
            since,
            since_created,
            reason,
        } => {
            let response = ctx
                .call(ctx.client.revoke_authority(v1::RevokeAuthorityRequest {
                    key_id,
                    invalid_from: since.map(timestamp),
                    since_created,
                    reason: reason.unwrap_or_default(),
                }))
                .await
                .map_err(refine)?;
            let revoked = Authority::from(&response.authority.unwrap_or_default());
            ctx.out.object(&RevokedAuthority(revoked))
        }
    }
}

/// `identity authority revoke`'s authority.
#[derive(Serialize)]
#[serde(transparent)]
struct RevokedAuthority(Authority);

impl TextRender for RevokedAuthority {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let authority = &self.0;
        let from = authority
            .revocation
            .as_ref()
            .map_or_else(|| "-".to_owned(), revocation_text);
        writeln!(w, "revoked authority {}, {from}", authority.key_id)
    }
}

/// A revocation, as text: `from <time> (<reason>)`.
fn revocation_text(revocation: &json::Revocation) -> String {
    let from = revocation.invalid_from.as_deref().unwrap_or("-");
    match &revocation.reason {
        Some(reason) => format!("from {from} ({reason})"),
        None => format!("from {from}"),
    }
}

/// `identity create`'s and `show`'s identity.
#[derive(Serialize)]
#[serde(transparent)]
struct Shown(Identity);

fn identity_pairs(identity: &Identity) -> Vec<(&'static str, String)> {
    let or_dash = |value: Option<&str>| value.unwrap_or("-").to_owned();
    vec![
        ("name", identity.name.clone()),
        ("id", identity.id.clone()),
        ("kind", or_dash(identity.kind.as_deref())),
        (
            "default",
            if identity.is_default { "yes" } else { "no" }.to_owned(),
        ),
        ("display name", or_dash(identity.display_name.as_deref())),
        ("email", or_dash(identity.email.as_deref())),
        ("created", or_dash(identity.created_at.as_deref())),
        (
            "revoked",
            identity
                .revocation
                .as_ref()
                .map_or_else(|| "-".to_owned(), revocation_text),
        ),
        ("live keys", identity.live_session_keys.to_string()),
        (
            "remote tokens",
            if identity.remote_token_names.is_empty() {
                "-".to_owned()
            } else {
                identity.remote_token_names.join(" ")
            },
        ),
        (
            "oidc",
            if identity.oidc_matches.is_empty() {
                "-".to_owned()
            } else {
                identity
                    .oidc_matches
                    .iter()
                    .map(|m| {
                        let state = if m.revocation.is_some() {
                            " (revoked)"
                        } else {
                            ""
                        };
                        format!("{} {} {}{state}", m.id, m.issuer, m.subject)
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            },
        ),
    ]
}

impl TextRender for Shown {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        block(w, &identity_pairs(&self.0))
    }
}

impl TextRow for Identity {
    const HEADER: &'static [&'static str] = &["NAME", "KIND", "STATE", "KEYS", "ID"];

    fn row(&self) -> Vec<String> {
        let state = match (&self.revocation, self.is_default) {
            (Some(_), _) => "revoked",
            (None, true) => "live, default",
            (None, false) => "live",
        };
        vec![
            self.name.clone(),
            self.kind.clone().unwrap_or_default(),
            state.to_owned(),
            self.live_session_keys.to_string(),
            self.id.clone(),
        ]
    }
}

/// `identity revoke`'s identity, with its linked tokens to revoke.
#[derive(Serialize)]
#[serde(transparent)]
struct RevokedIdentity(Identity);

impl TextRender for RevokedIdentity {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let identity = &self.0;
        let from = identity
            .revocation
            .as_ref()
            .map_or_else(|| "-".to_owned(), revocation_text);
        writeln!(w, "revoked identity {}, {from}", identity.name)?;
        if !identity.remote_token_names.is_empty() {
            writeln!(
                w,
                "Its linked remote tokens still work for reads and writes; revoke them:"
            )?;
            for name in &identity.remote_token_names {
                writeln!(w, "  reef remote token revoke {name}")?;
            }
        }
        Ok(())
    }
}

/// A key's state at this read: `live`, `expired`, `revoked` or `invalid`.
fn key_state(key: &SessionKey) -> &'static str {
    if !key.certificate_valid {
        return "invalid";
    }
    if key.revocation.is_some() {
        return "revoked";
    }
    let expired = key
        .not_after
        .as_deref()
        .and_then(|at| humantime::parse_rfc3339(at).ok())
        .is_some_and(|at| at < SystemTime::now());
    if expired { "expired" } else { "live" }
}

impl TextRow for SessionKey {
    const HEADER: &'static [&'static str] = &[
        "KEY",
        "IDENTITY",
        "ACTOR",
        "SESSION",
        "VALID UNTIL",
        "STATE",
    ];

    fn row(&self) -> Vec<String> {
        vec![
            short(&self.key_id).to_owned(),
            self.identity.clone(),
            self.actor.clone().unwrap_or_default(),
            self.session_id.clone(),
            self.not_after.clone().unwrap_or_default(),
            key_state(self).to_owned(),
        ]
    }
}

/// `identity session show`'s key.
#[derive(Serialize)]
#[serde(transparent)]
struct ShownKey(SessionKey);

impl TextRender for ShownKey {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let k = &self.0;
        let or_dash = |value: Option<&str>| value.unwrap_or("-").to_owned();
        block(
            w,
            &[
                ("key", k.key_id.clone()),
                (
                    "identity",
                    format!(
                        "{} ({})",
                        k.identity,
                        k.identity_kind.as_deref().unwrap_or("-")
                    ),
                ),
                ("actor", or_dash(k.actor.as_deref())),
                ("agent", or_dash(k.agent.as_deref())),
                ("session", k.session_id.clone()),
                ("presence", presence_text(k, None)),
                ("custody", or_dash(k.custody.as_deref())),
                ("valid from", or_dash(k.not_before.as_deref())),
                ("valid until", or_dash(k.not_after.as_deref())),
                ("issued", or_dash(k.issued_at.as_deref())),
                ("issuer", or_dash(k.issuer_kind.as_deref())),
                ("authority", k.authority_key_id.clone()),
                (
                    "keyless",
                    k.sigstore.as_ref().map_or_else(
                        || "-".to_owned(),
                        |s| {
                            format!(
                                "{} {}, log index {}",
                                s.oidc_issuer, s.oidc_subject, s.log_index
                            )
                        },
                    ),
                ),
                (
                    "revoked",
                    k.revocation
                        .as_ref()
                        .map_or_else(|| "-".to_owned(), revocation_text),
                ),
                (
                    "certificate",
                    if k.certificate_valid {
                        "valid"
                    } else {
                        "invalid"
                    }
                    .to_owned(),
                ),
                ("state", key_state(k).to_owned()),
            ],
        )
    }
}

/// `identity session issue`'s key: in text, never the private key.
#[derive(Serialize)]
#[serde(transparent)]
struct Issued(SessionKeyIssued);

impl TextRender for Issued {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let key = &self.0.key;
        writeln!(
            w,
            "key {} for {} as {}, session {}, valid until {}",
            short(&key.key_id),
            key.identity,
            key.actor.as_deref().unwrap_or("-"),
            key.session_id,
            key.not_after.as_deref().unwrap_or("-")
        )
    }
}

/// `identity session revoke`'s keys.
#[derive(Serialize)]
#[serde(transparent)]
struct RevokedKeys(Vec<SessionKey>);

impl TextRender for RevokedKeys {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        for key in &self.0 {
            let from = key
                .revocation
                .as_ref()
                .map_or_else(|| "-".to_owned(), revocation_text);
            writeln!(
                w,
                "revoked {} ({} as {}, session {}), {from}",
                short(&key.key_id),
                key.identity,
                key.actor.as_deref().unwrap_or("-"),
                key.session_id
            )?;
        }
        Ok(())
    }
}

/// `identity authority show`'s authorities: the current one first.
#[derive(Serialize)]
#[serde(transparent)]
struct Authorities(Vec<Authority>);

impl TextRender for Authorities {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        for authority in self.0.iter().filter(|a| a.current) {
            block(
                w,
                &[
                    ("key id", authority.key_id.clone()),
                    ("algorithm", authority.algorithm.clone()),
                    ("host", authority.host.clone()),
                    ("created", authority.created_at.clone().unwrap_or_default()),
                ],
            )?;
            write!(w, "{}", authority.public_key)?;
        }
        let retired: Vec<&Authority> = self.0.iter().filter(|a| !a.current).collect();
        if !retired.is_empty() {
            writeln!(w, "retired:")?;
            for authority in retired {
                let revoked = authority
                    .revocation
                    .as_ref()
                    .map(|revocation| format!(", revoked {}", revocation_text(revocation)))
                    .unwrap_or_default();
                writeln!(
                    w,
                    "  {} {} retired {}{revoked}",
                    authority.key_id,
                    authority.host,
                    authority.retired_at.as_deref().unwrap_or("-")
                )?;
            }
        }
        Ok(())
    }
}

/// `identity authority rotate`'s result.
#[derive(Serialize)]
#[serde(transparent)]
struct Rotated(AuthorityRotated);

impl TextRender for Rotated {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let rotated = &self.0;
        writeln!(w, "retired authority {}", rotated.retired.key_id)?;
        if let Some(revocation) = &rotated.retired.revocation {
            writeln!(
                w,
                "and revoked it {}: everything it issued from then reads revoked",
                revocation_text(revocation)
            )?;
        }
        writeln!(w, "current authority {}", rotated.current.key_id)?;
        write!(w, "{}", rotated.current.public_key)
    }
}

impl TextRow for Passkey {
    const HEADER: &'static [&'static str] = &[
        "IDENTITY",
        "LABEL",
        "FINGERPRINT",
        "ADDED",
        "LAST USED",
        "STATE",
        "ID",
    ];

    fn row(&self) -> Vec<String> {
        let date = |at: &Option<String>| {
            at.as_deref().map_or_else(
                || "-".to_owned(),
                |at| at.get(..16).unwrap_or(at).replace('T', " "),
            )
        };
        let added = match (&self.created_device, &self.created_web_session) {
            (Some(device), _) => format!("{} ({device})", date(&self.created_at)),
            (None, Some(session)) => format!("{} (web {})", date(&self.created_at), short(session)),
            (None, None) => date(&self.created_at),
        };
        let state = match (&self.removed_at, &self.removed_reason) {
            (None, _) => "live".to_owned(),
            (Some(at), Some(reason)) => format!("{reason} {}", date(&Some(at.clone()))),
            (Some(at), None) => format!("removed {}", date(&Some(at.clone()))),
        };
        vec![
            self.identity.clone(),
            self.label.clone(),
            short(&self.fingerprint).to_owned(),
            added,
            date(&self.last_used_at),
            state,
            self.id.clone(),
        ]
    }
}

/// `passkey list` in text: the table, then the `[passkeys]` lines that
/// pin every live passkey, by identity name, at the web UI's origin.
#[derive(Serialize)]
#[serde(transparent)]
struct Passkeys {
    items: Vec<Passkey>,
    /// Where the web UI is, when the daemon says (#346).
    #[serde(skip)]
    web_ui: Option<WebUiStatus>,
    /// The passkeys paired phones asked to add (R3.40).
    #[serde(skip)]
    waiting: Vec<PasskeyRequest>,
}

impl TextRender for Passkeys {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        for request in &self.waiting {
            writeln!(
                w,
                "{} wants to add {:?} for {} at {}: {}, digits {}. Approve with the same digits: reef identity passkey approve {} --code <digits>",
                request.device,
                request.label,
                request.identity,
                request.origin,
                request.id,
                request.code,
                request.id
            )?;
        }
        if !self.waiting.is_empty() {
            writeln!(w)?;
        }
        let rows: Vec<Vec<String>> = self.items.iter().map(TextRow::row).collect();
        let mut table = Vec::new();
        super::out::table(&mut table, Passkey::HEADER, &rows);
        w.write_all(&table)?;
        if self
            .items
            .iter()
            .all(|passkey| passkey.removed_at.is_some())
        {
            return Ok(());
        }
        writeln!(w)?;
        let local = match self.web_ui.as_ref().map(origin_to_pin) {
            Some(Ok(origin)) => Ok(origin),
            Some(Err(why)) => Err(why),
            None => Err(
                "this daemon is older than this `reef` and does not say where its web UI is. Restart it."
                    .to_owned(),
            ),
        };
        let snippet = passkeys_snippet(&self.items, local.as_ref().ok().copied());
        if let Err(why) = &local {
            let here = self
                .items
                .iter()
                .any(|passkey| passkey.removed_at.is_none() && passkey.origin.is_none());
            if here {
                writeln!(w, "No line to pin this machine's passkeys: {why}")?;
            }
        }
        if snippet.is_empty() {
            return Ok(());
        }
        writeln!(
            w,
            "To pin them, add to the destination's reef-policy.toml, after checking each is yours: anyone who can use the web UI can add a passkey, an agent included (the Passkeys page's snippet asks for a touch first); each passkey is pinned at the address it was added at:"
        )?;
        write!(w, "{snippet}")
    }
}

/// The origin a pin names, or why there is none: a kernel-chosen port ends
/// with the daemon's run, and one another process holds is not the daemon's.
fn origin_to_pin(web_ui: &WebUiStatus) -> Result<&str, String> {
    match (web_ui.state.as_str(), web_ui.site.as_deref()) {
        ("disabled", _) => Err("the web UI is off (`[ui] enabled = false`).".to_owned()),
        ("not_built", _) => Err("this daemon was built without the web UI.".to_owned()),
        ("unavailable", site) => Err(format!(
            "the web UI's address, {}, is not this daemon's now ({}). Do not touch a passkey on a page there.",
            site.unwrap_or("-"),
            web_ui.problem.as_deref().unwrap_or("unknown")
        )),
        (_, Some(site)) => Ok(site),
        _ => Err("a pin names the web UI's address, and this daemon's port changes at every start. Set `[ui] listen = \"127.0.0.1:<port>\"` in its config.toml, restart it, and list again.".to_owned()),
    }
}

/// The `[passkeys]` table pinning every live passkey of `passkeys` at the
/// origin it was added at, by identity name: a phone's at its own (R3.40),
/// this machine's at `local`, or left out when there is none to pin; empty
/// when none is left.
fn passkeys_snippet(passkeys: &[Passkey], local: Option<&str>) -> String {
    use std::fmt::Write as _;
    let mut pinned: std::collections::BTreeMap<&str, Vec<(&str, &str)>> =
        std::collections::BTreeMap::new();
    for passkey in passkeys.iter().filter(|p| p.removed_at.is_none()) {
        let Some(origin) = passkey.origin.as_deref().or(local) else {
            continue;
        };
        pinned
            .entry(passkey.identity.as_str())
            .or_default()
            .push((&passkey.fingerprint, origin));
    }
    if pinned.is_empty() {
        return String::new();
    }
    let mut snippet = "[passkeys]\n".to_owned();
    for (identity, fingerprints) in pinned {
        let bare = identity
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
        let key = if bare {
            identity.to_owned()
        } else {
            format!("{identity:?}")
        };
        let _ = writeln!(snippet, "{key} = [");
        for (fingerprint, origin) in fingerprints {
            let _ = writeln!(
                snippet,
                "  {{ fingerprint = {fingerprint:?}, origin = {origin:?} }},"
            );
        }
        let _ = writeln!(snippet, "]");
    }
    snippet
}

/// `passkey add`: the page opened, or its URL.
#[derive(Serialize)]
struct OpenedPasskeys(WebSession);

impl TextRender for OpenedPasskeys {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        match (&self.0.session_url, self.0.opened) {
            (_, true) => writeln!(w, "Opened the Passkeys page in your browser."),
            (Some(session_url), false) => writeln!(w, "{session_url}"),
            (None, false) => writeln!(w, "{}", self.0.url),
        }
    }
}

/// The stderr note after `passkey reset`, naming only what it did: with
/// no live passkeys, the keys it revoked were certified by passkeys removed
/// earlier.
fn reset_note(removed: usize, revoked: usize) -> Option<String> {
    let passkeys = |n: usize| format!("{n} passkey{}", if n == 1 { "" } else { "s" });
    let keys = |n: usize| format!("{n} key{}", if n == 1 { "" } else { "s" });
    match (removed, revoked) {
        (0, 0) => None,
        (0, revoked) => Some(format!(
            "reef: revoked {} from now, certified by passkeys removed earlier",
            keys(revoked)
        )),
        (removed, 0) => Some(format!(
            "reef: removed {}: no sign-off is verified with them again",
            passkeys(removed)
        )),
        (removed, revoked) => Some(format!(
            "reef: removed {} and revoked {} from now: no sign-off is verified with those passkeys again",
            passkeys(removed),
            keys(revoked)
        )),
    }
}

/// `passkey reset`: what it removed and revoked.
/// `passkey approve`: the request as resolved.
#[derive(Serialize)]
#[serde(transparent)]
struct Approved(PasskeyRequest);

impl TextRender for Approved {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let request = &self.0;
        match &request.passkey {
            Some(passkey) => writeln!(
                w,
                "approved {} {:?} from {} ({}), at {}",
                passkey.id,
                passkey.label,
                request.device,
                short(&passkey.fingerprint),
                request.origin
            ),
            None => writeln!(
                w,
                "{} {} from {} ({})",
                request.state, request.id, request.device, request.origin
            ),
        }
    }
}

#[derive(Serialize)]
#[serde(transparent)]
struct Reset(PasskeysReset);

impl TextRender for Reset {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        if self.0.removed.is_empty() {
            writeln!(w, "No live passkeys to remove.")?;
        }
        for passkey in &self.0.removed {
            writeln!(
                w,
                "removed {} {:?} ({})",
                passkey.id,
                passkey.label,
                short(&passkey.fingerprint)
            )?;
        }
        if self.0.revoked_key_ids.is_empty() {
            writeln!(w, "No unexpired keys to revoke.")?;
        }
        for key_id in &self.0.revoked_key_ids {
            writeln!(w, "revoked key {}", short(key_id))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod passkey_tests {
    use super::*;

    fn passkey(identity: &str, fingerprint: &str, removed: bool) -> Passkey {
        Passkey {
            id: "pk_0123456789abcdef".to_owned(),
            identity_id: "idn_1".to_owned(),
            identity: identity.to_owned(),
            label: "Touch ID".to_owned(),
            fingerprint: fingerprint.to_owned(),
            algorithm: -8,
            rp_id: "localhost".to_owned(),
            sign_count: 0,
            created_at: None,
            created_web_session: None,
            last_used_at: None,
            removed_at: removed.then(|| "2026-11-19T00:00:00Z".to_owned()),
            removed_reason: None,
            removed_web_session: None,
            origin: None,
            created_device: None,
            removed_device: None,
        }
    }

    #[test]
    fn presence_says_where_the_touch_ran_and_whether_it_is_pinned() {
        use reef_policy::Unpinned;
        let key = |origin: &str| {
            let mut key = v1::SessionKey {
                passkey_origin: origin.to_owned(),
                passkey: Some(v1::PasskeyRef {
                    label: "Touch ID".to_owned(),
                    ..v1::PasskeyRef::default()
                }),
                ..v1::SessionKey::default()
            };
            key.set_presence(v1::SessionPresence::UserVerified);
            SessionKey::from(&key)
        };
        let at = key("http://0123456789abcdef.reef.localhost:17333");
        let text = |pinned| presence_text(&at, pinned);
        let touch =
            "user_verified (passkey \"Touch ID\" at http://0123456789abcdef.reef.localhost:17333";
        assert_eq!(text(Some(Ok(()))), format!("{touch}, pinned here)"));
        assert_eq!(
            text(Some(Err(Unpinned::Passkey))),
            format!("{touch}, not pinned by this repository's policy)")
        );
        assert_eq!(
            text(Some(Err(Unpinned::Origin))),
            format!("{touch}, an origin this repository's policy does not pin)")
        );
        assert_eq!(text(None), format!("{touch})"));
        // A daemon too old to say where it ran.
        assert_eq!(
            presence_text(&key(""), None),
            "user_verified (passkey \"Touch ID\")"
        );
    }

    #[test]
    fn the_snippet_pins_live_passkeys_by_name() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let origin = "http://reef.localhost:17333";
        let live = [
            passkey("alice", &a, false),
            passkey("alice", &b, false),
            passkey("bob", &b, true),
            passkey("ci.main", &a, false),
        ];
        let snippet = passkeys_snippet(&live, Some(origin));
        let pin = |f: &str| format!("  {{ fingerprint = \"{f}\", origin = \"{origin}\" }},\n");
        assert_eq!(
            snippet,
            format!(
                "[passkeys]\nalice = [\n{}{}]\n\"ci.main\" = [\n{}]\n",
                pin(&a),
                pin(&b),
                pin(&a)
            )
        );
        let policy = format!("version = 1\n[owners]\nidentities = [\"alice\"]\n{snippet}");
        assert!(
            reef_policy::Policy::load(policy.as_bytes()).is_ok(),
            "the snippet loads as policy"
        );
        assert_eq!(
            passkeys_snippet(&[passkey("bob", &b, true)], Some(origin)),
            ""
        );

        // The text prints it only for a port that outlives the daemon's run.
        let text = |items: &[Passkey], web_ui: Option<WebUiStatus>| {
            let mut out = Vec::new();
            let items = items.to_vec();
            Passkeys {
                items,
                web_ui,
                waiting: Vec::new(),
            }
            .render(&mut out)
            .unwrap();
            String::from_utf8(out).unwrap()
        };
        let at = |state: &str, fixed: bool| WebUiStatus {
            state: state.to_owned(),
            origin: None,
            site: fixed.then(|| origin.to_owned()),
            problem: Some("another process answers there".to_owned()),
        };
        for state in ["bound", "unbound"] {
            assert!(text(&live, Some(at(state, true))).ends_with(&snippet));
        }
        for (web_ui, why) in [
            (Some(at("bound", false)), "[ui] listen"),
            (
                Some(at("unavailable", true)),
                "another process answers there",
            ),
            (Some(at("disabled", true)), "[ui] enabled"),
            (Some(at("not_built", true)), "built without"),
            (None, "older"),
        ] {
            let text = text(&live, web_ui);
            assert!(text.contains(why), "{why}: {text}");
            assert!(!text.contains("[passkeys]"), "{text}");
        }
        let removed = text(&[passkey("bob", &b, true)], Some(at("bound", true)));
        assert!(!removed.contains("[passkeys]"), "{removed}");

        // R3.40 31: a phone's passkey is pinned at the address it was added
        // at, even when this machine's cannot be.
        let phone_origin = "https://mac.example.ts.net:7470";
        let phone = Passkey {
            origin: Some(phone_origin.to_owned()),
            created_device: Some("iphone".to_owned()),
            ..passkey("alice", &b, false)
        };
        let both = [passkey("alice", &a, false), phone.clone()];
        assert_eq!(
            passkeys_snippet(&both, Some(origin)),
            format!(
                "[passkeys]\nalice = [\n{}  {{ fingerprint = \"{b}\", origin = \"{phone_origin}\" }},\n]\n",
                pin(&a)
            )
        );
        let text = text(&both, Some(at("bound", false)));
        assert!(text.contains("[ui] listen"), "{text}");
        assert!(text.ends_with(&format!(
            "[passkeys]\nalice = [\n  {{ fingerprint = \"{b}\", origin = \"{phone_origin}\" }},\n]\n"
        )), "{text}");
        assert!(!text.contains(&a), "{text}");
    }

    #[test]
    fn the_reset_note_names_only_what_happened() {
        assert_eq!(reset_note(0, 0), None);
        assert_eq!(
            reset_note(0, 1).as_deref(),
            Some("reef: revoked 1 key from now, certified by passkeys removed earlier")
        );
        assert_eq!(
            reset_note(2, 0).as_deref(),
            Some("reef: removed 2 passkeys: no sign-off is verified with them again")
        );
        assert_eq!(
            reset_note(1, 3).as_deref(),
            Some(
                "reef: removed 1 passkey and revoked 3 keys from now: no sign-off is verified with those passkeys again"
            )
        );
    }
}
