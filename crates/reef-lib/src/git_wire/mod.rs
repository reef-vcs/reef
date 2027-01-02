//! Reef's own fetch, for a machine without a git program (R4.14, ADR 0070):
//! HTTPS and SSH over gitoxide, with the settings it cannot honour refused
//! by name before anything is sent.
//!
//! It runs as a process of its own ([`serve`]), so that the deadline, the
//! memory limit and the daemon's stop end it, its helpers and its `ssh` as
//! they end git. It writes git's objects, checks that everything each commit
//! reaches is here, and answers with the commits. It moves no ref: a process
//! that may be killed must never hold one of git's locks, which would stay and
//! stop the repository. Who asked moves jj's fetched refs (`move_refs`).

mod connected;
mod credentials;
mod http;
mod quarantine;
mod receive;
mod settings;
mod ssh;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use gix::ObjectId;
use gix::protocol::transport::Protocol;
use gix::protocol::transport::client::blocking_io::Transport;
use gix::protocol::transport::client::blocking_io::http::Transport as HttpTransport;
use gix::refs::Target as RefTarget;
use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};
use gix::url::Scheme;
use serde::{Deserialize, Serialize};

use crate::jj::push::GitFailure;
use settings::{Asked, Config, Env, Target, Unsupported};

pub(crate) use quarantine::Quarantine;

/// The variable that makes a process run one fetch. Its value is a
/// [`Request`].
pub const ENV: &str = "REEF_GIT_ENGINE";

/// Room for packs in this process's stores. gitoxide fixes it when a store
/// opens, at a tenth more than the packs there and 32 at least, and other
/// fetches add packs while one runs.
const SLOTS: gix::odb::store::init::Slots = gix::odb::store::init::Slots::AsNeededByDiskState {
    multiplier: 1.1,
    minimum: 1024,
};

/// What one fetch is asked to do.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    /// The git directory.
    pub git_dir: PathBuf,
    /// The remote, by name.
    pub remote: String,
    /// The branches, by name.
    pub branches: Vec<String>,
    /// Where the [`Response`] is written.
    pub response: PathBuf,
    /// The directory, made and held by who asks, that the pack is taken into.
    pub quarantine: PathBuf,
}

/// What one fetch answers: the commit the remote has at each branch asked for,
/// as hexadecimal, and `None` where it has no such branch.
pub type Response = Result<Vec<Option<String>>, Failure>;

/// Why Reef's own fetch did not move the refs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Failure {
    /// As git would report it on its standard error.
    Git(String),
    /// A setting or variable it cannot honour, by name.
    Setting(String),
    /// Something only git does.
    Required(Requirement),
    /// The `ssh` program is not there.
    NoSsh(String),
    /// The repository has lost something a fetch reads.
    Damaged {
        /// What is gone.
        lost: String,
        /// As git would report the failure it caused.
        stderr: String,
    },
}

/// What Reef's own code leaves to git.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Requirement {
    /// A shallow repository.
    Shallow,
    /// A partial clone.
    Partial,
    /// A remote that is a path on this machine.
    LocalRemote,
    /// A remote over `git://` or a remote helper.
    Protocol,
}

impl Requirement {
    /// The word an error's metadata names it by.
    pub fn as_str(self) -> &'static str {
        match self {
            Requirement::Shallow => "shallow",
            Requirement::Partial => "partial",
            Requirement::LocalRemote => "local_remote",
            Requirement::Protocol => "protocol",
        }
    }
}

impl std::fmt::Display for Requirement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Requirement::Shallow => "a shallow repository",
            Requirement::Partial => "a partial clone",
            Requirement::LocalRemote => "a remote that is a path on this machine",
            Requirement::Protocol => "a remote that is not HTTP, HTTPS or SSH",
        })
    }
}

impl Failure {
    fn git(text: String) -> Failure {
        Failure::Git(text)
    }

    /// git's words, for a test.
    #[cfg(test)]
    fn text(&self) -> String {
        match self {
            Failure::Git(text) => text.clone(),
            other => format!("{other:?}"),
        }
    }
}

impl From<Unsupported> for Failure {
    fn from(Unsupported(name): Unsupported) -> Failure {
        Failure::Setting(name)
    }
}

/// With the `testing` feature, what a test asks of the fetch that reaches
/// `step`. `REEF_TEST_FETCH_STEP` names a file: `<step>` there ends the
/// process as a kill would, and `<step> <milliseconds>` asks it to wait that
/// long. The file is removed, so that one fetch alone does either.
#[doc(hidden)]
pub fn asked(step: &str) -> Option<Duration> {
    if !cfg!(feature = "testing") {
        return None;
    }
    let file = std::env::var_os("REEF_TEST_FETCH_STEP")?;
    let text = std::fs::read_to_string(&file).ok()?;
    let mut words = text.split_whitespace();
    if words.next() != Some(step) {
        return None;
    }
    let _ = std::fs::remove_file(file);
    match words.next() {
        Some(milliseconds) => milliseconds.parse().ok().map(Duration::from_millis),
        // No destructor runs, as none does in a killed process.
        None => std::process::exit(137),
    }
}

/// [`asked`], waiting here.
pub(crate) fn step(step: &str) {
    if let Some(wait) = asked(step) {
        std::thread::sleep(wait);
    }
}

/// Whether this process was started to run a fetch.
pub fn requested() -> bool {
    std::env::var_os(ENV).is_some()
}

/// Runs the fetch [`ENV`] asks for and writes its [`Response`]. Call it first
/// in `main`, when [`requested`].
pub fn serve() -> ExitCode {
    let request = std::env::var(ENV)
        .map_err(|error| error.to_string())
        .and_then(|text| serde_json::from_str::<Request>(&text).map_err(|e| e.to_string()));
    let outcome = request.and_then(|request| {
        let response = run(&request, &|name| std::env::var_os(name));
        let text = serde_json::to_vec(&response).map_err(|error| error.to_string())?;
        std::fs::write(&request.response, text).map_err(|error| error.to_string())?;
        step("answering");
        Ok(())
    });
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            use std::io::Write as _;
            let _ = writeln!(std::io::stderr(), "fatal: {ENV}: {error}");
            ExitCode::from(128)
        }
    }
}

/// The first executable named `name` on `PATH`.
pub fn on_path(name: &str, env: Env<'_>) -> Option<PathBuf> {
    let path: OsString = env("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Something that went wrong in the repository or the protocol, in git's
/// form.
fn fatal(error: impl std::fmt::Display) -> Failure {
    Failure::git(format!("fatal: {error}"))
}

fn run(request: &Request, env: Env<'_>) -> Response {
    let options = gix::open::Options::default()
        .open_path_as_is(true)
        .object_store_slots(SLOTS)
        .config_overrides([
            // For a reflog; and a server that is shallow is refused.
            "committer.name=reef",
            "committer.email=reef@localhost",
            "clone.rejectShallow=true",
            // Every read here asks what is stored, not what `refs/replace`
            // shows in its place.
            "core.useReplaceRefs=false",
        ]);
    let repo = gix::open_opts(&request.git_dir, options).map_err(fatal)?;
    let config = Arc::new(Config::of(&repo));
    if repo.is_shallow().map_err(fatal)? {
        return Err(Failure::Required(Requirement::Shallow));
    }
    if config.is_partial() {
        return Err(Failure::Required(Requirement::Partial));
    }
    let target = target(&config, &request.remote)?;
    let scheme = target.url.scheme.as_str();
    if !config.allows_protocol(scheme, Asked::ByPerson, env) {
        return Err(Failure::git(format!(
            "fatal: transport '{scheme}' not allowed"
        )));
    }
    config.check(&request.remote, &target, env)?;
    let unpack_below = config.unpack_below()?;
    if target.url.password().is_some()
        && config
            .last("transfer", "credentialsinurl")
            .is_some_and(|value| value.eq_ignore_ascii_case("die"))
    {
        return Err(Failure::git(format!(
            "fatal: URL '{}' uses plaintext credentials",
            crate::jj::push::redact(&target.text)
        )));
    }
    let version = match config.last("protocol", "version") {
        Some("0") => Protocol::V0,
        Some("1") => Protocol::V1,
        _ => Protocol::V2,
    };
    let into = Destination {
        repo: &repo,
        request,
        unpack_below,
        sync_loose: config.syncs_loose_objects(),
    };
    let outcome = if target.is_http() {
        over_http(&into, &config, &target, version, env)
    } else {
        over_ssh(&into, &config, &target, version, env)
    };
    match outcome {
        Ok(commits) => Ok(commits
            .into_iter()
            .map(|commit| commit.map(|id| id.to_string()))
            .collect()),
        // A failure with no cause of its own in git's words: say so where the
        // repository has lost something.
        Err(Failure::Git(stderr))
            if crate::jj::push::classify_stderr(&stderr) == GitFailure::Other =>
        {
            Err(match lost(&repo) {
                Some(lost) => Failure::Damaged { lost, stderr },
                None => Failure::Git(stderr),
            })
        }
        Err(failure) => Err(failure),
    }
}

/// What `repo` has lost that a fetch reads: a pack or index with nothing in
/// it, or the commit a ref names, or that commit's tree. A power cut can leave
/// any of them. `None` when all are there.
fn lost(repo: &gix::Repository) -> Option<String> {
    let packs = repo.objects.store_ref().path().join("pack");
    for entry in std::fs::read_dir(packs).into_iter().flatten().flatten() {
        let named = entry.file_name();
        let named = Path::new(&named);
        if named
            .extension()
            .is_some_and(|extension| extension == "pack" || extension == "idx")
            && entry.metadata().is_ok_and(|meta| meta.len() == 0)
        {
            return Some(format!("objects/pack/{} is empty", named.display()));
        }
    }
    quarantine::list_packs(repo);
    let references = repo.references().ok()?;
    references.all().ok()?.flatten().find_map(|reference| {
        let id = reference.try_id()?.detach();
        (!readable(repo, id))
            .then(|| format!("what {} names cannot be read", reference.name().as_bstr()))
    })
}

/// Whether the object `id` is there, and the tree too if it is a commit.
fn readable(repo: &gix::Repository, id: ObjectId) -> bool {
    match repo.try_find_header(id) {
        Ok(Some(header)) if header.kind() == gix::object::Kind::Commit => repo
            .find_commit(id)
            .ok()
            .and_then(|commit| commit.tree_id().ok().map(gix::Id::detach))
            .is_some_and(|tree| matches!(repo.try_find_header(tree), Ok(Some(_)))),
        Ok(Some(_)) => true,
        _ => false,
    }
}

/// Where `remote` is fetched from, when Reef can go there.
fn target(config: &Config, remote: &str) -> Result<Target, Failure> {
    let no_repository = || {
        Failure::git(format!(
            "fatal: '{remote}' does not appear to be a git repository"
        ))
    };
    let text = config.remote_url(remote).ok_or_else(no_repository)?;
    // `<helper>::<address>` names a remote helper.
    if text.contains("::") && !text.contains("://") {
        return Err(Failure::Required(Requirement::Protocol));
    }
    let url = gix::url::parse(text.as_str()).map_err(|_| {
        Failure::git(format!(
            "fatal: '{}' is not a URL git reads",
            crate::jj::push::redact(&text)
        ))
    })?;
    match url.scheme {
        Scheme::Http | Scheme::Https | Scheme::Ssh => Ok(Target { url, text }),
        Scheme::File => Err(Failure::Required(Requirement::LocalRemote)),
        _ => Err(Failure::Required(Requirement::Protocol)),
    }
}

/// What a fetch writes into, and how.
struct Destination<'a> {
    repo: &'a gix::Repository,
    request: &'a Request,
    /// A pack of fewer objects is written loose.
    unpack_below: u64,
    /// Whether those are synced.
    sync_loose: bool,
}

fn over_http(
    into: &Destination<'_>,
    config: &Arc<Config>,
    target: &Target,
    version: Protocol,
    env: Env<'_>,
) -> Result<Vec<Option<ObjectId>>, Failure> {
    let settings = config.http(&target.url, env);
    let mut secrets: Vec<String> = settings
        .extra_headers
        .iter()
        .filter_map(|header| header.split_once(':'))
        .flat_map(|(_, value)| {
            let value = value.trim();
            // The whole value, and what follows a scheme such as `Bearer`.
            [value, value.split_once(' ').map_or("", |(_, token)| token)]
        })
        // Anything shorter is no token, and replacing it would garble text.
        .filter(|value| value.len() >= 8)
        .map(str::to_owned)
        .collect();
    secrets.extend(target.url.password().map(str::to_owned));
    let client = http::Client::new(
        &target.text,
        settings,
        config.url_check(&into.request.remote, env),
        http::LowSpeed::default(),
    )?;
    let failed = client.failure();
    // The URL a helper is asked about is the one the remote moved to, and
    // its settings are that URL's.
    let mut helpers = None;
    let askpass = askpass(config, env);
    // git sends a password the URL names only once a server asks, and only to
    // the URL's own scheme, host and port; gitoxide would send it first.
    let mut url = target.url.clone();
    let password = url.set_password(None);
    let mut authenticate = |action: gix::credentials::helper::Action| {
        if let gix::credentials::helper::Action::Get(context) = &action {
            let url = context
                .url
                .as_ref()
                .map_or_else(|| target.text.clone(), ToString::to_string);
            let parsed = gix::url::parse(url.as_str()).unwrap_or_else(|_| target.url.clone());
            let own = password
                .clone()
                .filter(|_| http::same_origin(&url, &target.text))
                .map(|password| (target.url.user().unwrap_or_default().to_owned(), password));
            helpers = Some(credentials::Helpers::new(
                config.credentials(&parsed),
                own,
                askpass,
                env,
                &crate::jj::push::redact(&url),
            ));
        }
        match &mut helpers {
            Some(helpers) => helpers.act(action, !failed.kept_back()),
            None => Ok(None),
        }
    };
    let transport = HttpTransport::new_http(client, url, version, false);
    let fetched = fetch(into, transport, Some(&mut authenticate));
    fetched.map_err(|why| {
        let (refused, passwords) = match helpers {
            Some(helpers) => (helpers.failure, helpers.secrets),
            None => (None, Vec::new()),
        };
        secrets.extend(passwords);
        secrets.extend(failed.sent());
        let failure = match refused.or_else(|| failed.take()) {
            Some(failure) => failure,
            None => fatal(why),
        };
        redacted(failure, &secrets)
    })
}

fn over_ssh(
    into: &Destination<'_>,
    config: &Config,
    target: &Target,
    version: Protocol,
    env: Env<'_>,
) -> Result<Vec<Option<ObjectId>>, Failure> {
    // gitoxide cannot read version 1 over SSH; version 0 says the same.
    let version = match version {
        Protocol::V1 => Protocol::V0,
        other => other,
    };
    let (mut stream, session) = ssh::connect(config, target, version, env)?;
    match fetch(into, &mut stream, None) {
        Ok(commits) => {
            drop(stream);
            session.end();
            Ok(commits)
        }
        Err(why) => {
            drop(stream);
            let secrets: Vec<String> = target
                .url
                .password()
                .map(str::to_owned)
                .into_iter()
                .collect();
            Err(redacted(session.failure(&why), &secrets))
        }
    }
}

/// The setting that would have git ask a program for a password. git takes
/// the first of `GIT_ASKPASS`, `core.askPass` and `SSH_ASKPASS` that is set,
/// empty or not.
fn askpass(config: &Config, env: Env<'_>) -> Option<&'static str> {
    let (name, set) = if let Some(value) = env("GIT_ASKPASS") {
        ("GIT_ASKPASS", !value.is_empty())
    } else if let Some(value) = config.last("core", "askpass") {
        ("core.askPass", !value.is_empty())
    } else {
        let value = env("SSH_ASKPASS")?;
        ("SSH_ASKPASS", !value.is_empty())
    };
    set.then_some(name)
}

fn redacted(failure: Failure, secrets: &[String]) -> Failure {
    let Failure::Git(mut text) = failure else {
        return failure;
    };
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        text = text.replace(secret.as_str(), "***");
    }
    Failure::Git(crate::jj::push::redact(&text))
}

/// Writes what the server says beside the pack to standard error, where the
/// guard bounds it as it bounds git's: a server that never stops saying ends
/// at the output limit.
struct Said;

impl gix::progress::Count for Said {
    fn set(&self, _: usize) {}

    fn step(&self) -> usize {
        0
    }

    fn inc_by(&self, _: usize) {}

    fn counter(&self) -> gix::progress::StepShared {
        gix::progress::StepShared::default()
    }
}

impl gix::progress::Progress for Said {
    fn init(&mut self, _: Option<usize>, _: Option<gix::progress::Unit>) {}

    fn set_name(&mut self, name: String) {
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), "remote: {name}");
    }

    fn name(&self) -> Option<String> {
        None
    }

    fn id(&self) -> gix::progress::Id {
        gix::progress::UNKNOWN
    }

    fn message(&self, _: gix::progress::MessageLevel, message: String) {
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), "remote: {message}");
    }
}

impl gix::NestedProgress for Said {
    type SubProgress = Said;

    fn add_child(&mut self, _: impl Into<String>) -> Said {
        Said
    }

    fn add_child_with_id(&mut self, _: impl Into<String>, _: gix::progress::Id) -> Said {
        Said
    }
}

type Authenticate<'a> =
    &'a mut dyn FnMut(
        gix::credentials::helper::Action,
    ) -> gix::Result<Option<gix::credentials::protocol::Outcome>>;

/// Lists the remote's branches, takes the pack, checks it and writes it in,
/// and answers with the commits. `Err` is why, as gitoxide or the check words
/// it.
fn fetch<T: Transport>(
    into: &Destination<'_>,
    transport: T,
    authenticate: Option<Authenticate<'_>>,
) -> Result<Vec<Option<ObjectId>>, String> {
    let &Destination {
        repo,
        request,
        unpack_below,
        sync_loose,
    } = into;
    let wanted: Vec<String> = request
        .branches
        .iter()
        .map(|branch| format!("refs/heads/{branch}"))
        .collect();
    let quarantine = Quarantine::open(&request.quarantine, repo).map_err(chain)?;
    let incoming = quarantine.repository(repo).map_err(chain)?;
    let mut transport = transport;
    let (ref_map, mut handshake) = receive::list(&mut transport, authenticate, &wanted)?;
    step("listed");
    // Only the names asked for: a server's other names go nowhere.
    let advertised: Vec<Option<ObjectId>> = wanted
        .iter()
        .map(|name| {
            ref_map.remote_refs.iter().find_map(|reference| {
                let (found, target, peeled) = reference.unpack();
                (found == name.as_str()).then(|| peeled.or(target).map(ToOwned::to_owned))?
            })
        })
        .collect();
    let tips: Vec<ObjectId> = advertised.iter().flatten().copied().collect();
    let mut pack = None;
    let mut all_here = tips.is_empty();
    if !tips.is_empty() {
        if ref_map.object_hash != incoming.object_hash() {
            return Err(format!(
                "cannot fetch from a remote that uses {} into a repository that uses {}",
                ref_map.object_hash,
                incoming.object_hash()
            ));
        }
        // As git asks: whether each commit is here with all it reaches.
        let complete: Vec<bool> = ref_map
            .mappings
            .iter()
            .map(|mapping| {
                mapping
                    .remote
                    .as_id()
                    .is_some_and(|id| connected::check(&incoming, &[id.to_owned()]).is_ok())
            })
            .collect();
        all_here = complete.iter().all(|&here| here);
        let wanted = receive::Wanted {
            incoming: &incoming,
            ref_map: &ref_map,
            complete: &complete,
        };
        pack = receive::receive(
            wanted,
            &quarantine.packs_taken(),
            &mut handshake,
            &mut transport,
            Said,
        )?;
        step("received");
    }
    if handshake.server_protocol_version == Protocol::V2 {
        // So that a server that waits for more ends; one already gone is no
        // failure.
        let _ = gix::protocol::indicate_end_of_interaction(&mut transport, false);
    }
    // Nothing new was asked for when every commit was found complete above.
    if !all_here {
        // The pack that has just arrived too.
        quarantine::list_packs(&incoming);
        connected::check(&incoming, &tips)
            .map_err(|why| format!("the remote did not send all necessary objects: {why}"))?;
    }
    match pack {
        // A pack for each small fetch would fill the object store of whoever
        // keeps the repository open, with no git to merge them.
        Some(pack) if u64::from(pack.index.num_objects) < unpack_below => {
            quarantine.unpack(repo, &pack, sync_loose)?;
        }
        Some(pack) => quarantine.admit(pack).map_err(chain)?,
        None => {}
    }
    step("admitted");
    Ok(advertised)
}

fn chain(error: impl std::error::Error + 'static) -> String {
    crate::error::ErrorChain(&error).to_string()
}

/// Sets each branch's fetched ref to the commit the remote has, and deletes
/// that of a branch the remote lacks, all or none. It takes git's locks, so
/// run it where nothing kills the process.
pub(crate) fn move_refs(
    repo: &gix::Repository,
    remote: &str,
    branches: &[String],
    commits: &[Option<ObjectId>],
) -> Result<(), String> {
    let mut edits = Vec::new();
    for (branch, commit) in branches.iter().zip(commits) {
        let name = format!("{}{remote}/{branch}", crate::jj::fetch::FETCHED_NAMESPACE);
        let name: gix::refs::FullName = name.as_str().try_into().map_err(chain)?;
        let change = match commit {
            Some(commit) => Change::Update {
                log: LogChange {
                    message: "fetch".into(),
                    ..LogChange::default()
                },
                expected: PreviousValue::Any,
                new: RefTarget::Object(*commit),
            },
            None if repo
                .try_find_reference(name.as_ref())
                .map_err(chain)?
                .is_none() =>
            {
                continue;
            }
            None => Change::Delete {
                expected: PreviousValue::Any,
                log: RefLog::AndReference,
            },
        };
        edits.push(RefEdit {
            change,
            name,
            deref: false,
        });
    }
    repo.edit_references(edits).map_err(chain)?;
    Ok(())
}
