//! The git settings Reef's own git code reads, and the table of those it can
//! honour (ADR 0070, amendment 2). A setting that changes where or how a
//! fetch connects and is not in [`TABLE`] stops the fetch and is named.
//!
//! Only what applies counts: `http.*` and `credential.*` for an HTTP remote,
//! `ssh.*` and `core.sshCommand` for an SSH one, `remote.<name>.*` for the
//! remote fetched, and a setting scoped to a URL for the URLs it matches,
//! chosen as git chooses: of `http.*` the most specific match wins, and of
//! `credential.*` every match counts, in order.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use gix::bstr::ByteSlice as _;
use gix::url::Scheme;

use super::Failure;

/// The process environment, as [`std::env::var_os`] reads it.
pub(super) type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// What Reef's own git code does with a setting.
#[derive(Clone, Copy, Debug)]
enum Rule {
    /// Read and followed.
    Followed,
    /// Changes nothing about where or how a fetch connects.
    Harmless,
    /// Honoured only as this boolean.
    Bool(bool),
    /// Honoured only as one of these, compared without case.
    OneOf(&'static [&'static str]),
}

/// The settings known, as (section, name, rule), in lower case. A setting of
/// one of [`GUARDED`] that is missing here is one Reef cannot honour.
const TABLE: &[(&str, &str, Rule)] = &[
    ("http", "extraheader", Rule::Followed),
    ("http", "useragent", Rule::Followed),
    ("http", "followredirects", Rule::Followed),
    ("http", "sslcainfo", Rule::Followed),
    // An empty one turns the environment's proxy off; see `proxy`.
    ("http", "proxy", Rule::Followed),
    ("http", "sslverify", Rule::Bool(true)),
    ("http", "version", Rule::OneOf(&["http/1.1"])),
    ("http", "emptyauth", Rule::Bool(false)),
    // git's environment for a fetch sets its own low-speed limits over these.
    ("http", "lowspeedlimit", Rule::Harmless),
    ("http", "lowspeedtime", Rule::Harmless),
    ("http", "postbuffer", Rule::Harmless),
    ("http", "maxrequests", Rule::Harmless),
    ("http", "minsessions", Rule::Harmless),
    ("http", "keepaliveidle", Rule::Harmless),
    ("http", "keepaliveinterval", Rule::Harmless),
    ("http", "keepalivecount", Rule::Harmless),
    ("http", "noepsv", Rule::Harmless),
    ("credential", "helper", Rule::Followed),
    ("credential", "username", Rule::Followed),
    ("credential", "usehttppath", Rule::Followed),
    // Reef's own code never prompts, and refuses a newline in a value.
    ("credential", "interactive", Rule::Harmless),
    ("credential", "protectprotocol", Rule::Harmless),
    ("credential", "protectnewline", Rule::Harmless),
    ("credential", "sanitizeprompt", Rule::Harmless),
    ("remote", "url", Rule::Followed),
    ("remote", "proxy", Rule::Followed),
    // What a fetch of named branches with `--refmap= --no-tags --prune`
    // does not read, and what only a push reads.
    ("remote", "fetch", Rule::Harmless),
    ("remote", "pushurl", Rule::Harmless),
    ("remote", "push", Rule::Harmless),
    ("remote", "pushdefault", Rule::Harmless),
    ("remote", "pushoption", Rule::Harmless),
    ("remote", "mirror", Rule::Harmless),
    ("remote", "receivepack", Rule::Harmless),
    ("remote", "prune", Rule::Harmless),
    ("remote", "prunetags", Rule::Harmless),
    ("remote", "tagopt", Rule::Harmless),
    ("remote", "skipdefaultupdate", Rule::Harmless),
    ("remote", "skipfetchall", Rule::Harmless),
    ("remote", "followremotehead", Rule::Harmless),
    ("remote", "gh-resolved", Rule::Harmless),
    ("remote", "glab-resolved", Rule::Harmless),
    ("url", "insteadof", Rule::Followed),
    ("url", "pushinsteadof", Rule::Harmless),
    ("ssh", "variant", Rule::OneOf(&["auto", "ssh", "simple"])),
    ("core", "sshcommand", Rule::Followed),
    // A pack and its index are always synced, as git does by default, and
    // loose objects where these ask. Left out: gitoxide writes the refs, so
    // `reference` does not sync them, and no value turns a pack's sync off.
    ("core", "fsync", Rule::Followed),
    ("core", "fsyncobjectfiles", Rule::Followed),
    // Every sync is a full one, which the other methods are weaker than.
    ("core", "fsyncmethod", Rule::Harmless),
    // A fetch leaves the modes of what it writes to the umask.
    (
        "core",
        "sharedrepository",
        Rule::OneOf(&["", "false", "no", "off", "umask", "0"]),
    ),
    ("protocol", "allow", Rule::Followed),
    ("protocol", "version", Rule::OneOf(&["0", "1", "2"])),
    ("transfer", "credentialsinurl", Rule::Followed),
    ("transfer", "fsckobjects", Rule::Bool(false)),
    ("transfer", "unpacklimit", Rule::Followed),
    ("transfer", "advertisesid", Rule::Harmless),
    ("transfer", "advertiseobjectinfo", Rule::Harmless),
    ("transfer", "bundleuri", Rule::Harmless),
    ("transfer", "hiderefs", Rule::Harmless),
    ("fetch", "fsckobjects", Rule::Bool(false)),
    ("fetch", "unpacklimit", Rule::Followed),
];

/// The sections in which a setting missing from [`TABLE`] is refused.
const GUARDED: [&str; 7] = [
    "http",
    "credential",
    "remote",
    "url",
    "ssh",
    "protocol",
    "transfer",
];

/// The variables [`Config::check_url`] reads.
const URL_VARIABLES: [&str; 8] = [
    "HOME",
    "http_proxy",
    "https_proxy",
    "HTTPS_PROXY",
    "all_proxy",
    "ALL_PROXY",
    "no_proxy",
    "NO_PROXY",
];

/// [`Config::check_url`] for one fetch, asked where the connection runs.
pub(super) type CheckUrl = Box<dyn Fn(&gix::Url) -> Result<(), Unsupported> + Send + Sync>;

/// The settings that list values, where an empty one starts the list again.
const LISTS: [(&str, &str); 2] = [("http", "extraheader"), ("credential", "helper")];

/// One `name = value` of git's configuration, in the order git reads them.
#[derive(Clone, Debug)]
pub(super) struct Entry {
    /// In lower case.
    section: String,
    subsection: Option<String>,
    /// As written.
    name: String,
    /// `None` for a name without `=`, which is true.
    value: Option<String>,
}

impl Entry {
    /// The setting's name, without its value, which may be a secret.
    fn key(&self) -> String {
        match &self.subsection {
            Some(subsection) => format!(
                "{}.{}.{}",
                self.section,
                push_redacted(subsection),
                self.name
            ),
            None => format!("{}.{}", self.section, self.name),
        }
    }
}

/// A URL a user wrote into a setting's name, without its user information.
fn push_redacted(text: &str) -> String {
    crate::jj::push::redact(text)
}

/// The git configuration of one repository, as read now.
#[derive(Debug)]
pub(super) struct Config {
    entries: Vec<Entry>,
}

/// The effective values of one section's settings for a URL, by lower-case
/// name: all of a list's, else the one that wins.
type Effective<'a> = BTreeMap<String, Vec<&'a Entry>>;

/// A setting, or a variable, that Reef's own git code cannot honour, by name.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Unsupported(pub(super) String);

/// Where a fetch connects.
#[derive(Clone, Debug)]
pub(super) struct Target {
    /// The URL after `insteadOf`.
    pub(super) url: gix::Url,
    /// The same, as text.
    pub(super) text: String,
}

impl Target {
    pub(super) fn is_http(&self) -> bool {
        matches!(self.url.scheme, Scheme::Http | Scheme::Https)
    }
}

/// Who named the URL a protocol is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Asked {
    /// The person's own configuration.
    ByPerson,
    /// A server's `Location`, which `protocol.<name>.allow = user` does not
    /// trust.
    ByRedirect,
}

/// What an HTTP connection follows.
#[derive(Debug, Default)]
pub(super) struct Http {
    pub(super) extra_headers: Vec<String>,
    pub(super) user_agent: Option<String>,
    pub(super) redirects: Redirects,
    pub(super) ca_info: Option<PathBuf>,
    /// The protocols a redirect may not lead to.
    pub(super) no_redirect_to: Vec<&'static str>,
}

/// `http.followRedirects`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Redirects {
    /// Only for the first request, git's default.
    #[default]
    Initial,
    Always,
    Never,
}

/// What asking for a URL's credentials follows.
#[derive(Debug, Default)]
pub(super) struct Credentials {
    pub(super) helpers: Vec<String>,
    pub(super) username: Option<String>,
    pub(super) use_http_path: bool,
}

impl Config {
    /// The configuration `repo` was opened with: system, user, repository,
    /// environment and what they include.
    pub(super) fn of(repo: &gix::Repository) -> Config {
        let snapshot = repo.config_snapshot();
        let mut entries = Vec::new();
        for section in snapshot.plumbing().sections() {
            let name = section.header().name().to_string().to_ascii_lowercase();
            let subsection = section.header().subsection_name().map(ToString::to_string);
            for (key, value) in section.body() {
                // gitoxide gives a name without `=`, which git reads as true,
                // an empty value too.
                let unset = value.is_empty() && section.body().value_implicit(&key) == Some(None);
                entries.push(Entry {
                    section: name.clone(),
                    subsection: subsection.clone(),
                    value: (!unset).then(|| value.to_string()),
                    name: key,
                });
            }
        }
        Config { entries }
    }

    fn section<'a>(&'a self, section: &'a str) -> impl Iterator<Item = &'a Entry> {
        self.entries
            .iter()
            .filter(move |entry| entry.section == section)
    }

    /// The last value of `section.name`, with no subsection.
    pub(super) fn last(&self, section: &str, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .rfind(|entry| {
                entry.section == section
                    && entry.subsection.is_none()
                    && entry.name.eq_ignore_ascii_case(name)
            })
            .map(|entry| entry.value.as_deref().unwrap_or("true"))
    }

    /// The last value of `section.<subsection>.name`.
    fn last_of(&self, section: &str, subsection: &str, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .rfind(|entry| {
                entry.section == section
                    && entry.subsection.as_deref() == Some(subsection)
                    && entry.name.eq_ignore_ascii_case(name)
            })
            .map(|entry| entry.value.as_deref().unwrap_or("true"))
    }

    /// Whether the repository holds only part of its history's objects.
    pub(super) fn is_partial(&self) -> bool {
        self.last("extensions", "partialclone").is_some()
            || self.section("remote").any(|entry| {
                entry.name.eq_ignore_ascii_case("promisor") && boolean(entry.value.as_deref())
            })
    }

    /// The URL git fetches `remote` from: its first `url`, rewritten by the
    /// longest matching `url.<base>.insteadOf`.
    pub(super) fn remote_url(&self, remote: &str) -> Option<String> {
        let mut urls: Vec<&str> = Vec::new();
        for entry in self.section("remote") {
            if entry.subsection.as_deref() == Some(remote) && entry.name.eq_ignore_ascii_case("url")
            {
                match entry.value.as_deref() {
                    Some("") | None => urls.clear(),
                    Some(url) => urls.push(url),
                }
            }
        }
        let url = (*urls.first()?).to_owned();
        let rewrite = self
            .section("url")
            .filter(|entry| entry.name.eq_ignore_ascii_case("insteadof"))
            .filter_map(|entry| Some((entry.subsection.as_deref()?, entry.value.as_deref()?)))
            .filter(|(_, from)| !from.is_empty() && url.starts_with(from))
            .max_by_key(|(_, from)| from.len());
        Some(match rewrite {
            Some((base, from)) => format!("{base}{}", &url[from.len()..]),
            None => url,
        })
    }

    /// The settings of `section` that apply to `url`, as git's `urlmatch`
    /// picks them: of a name, an entry is taken when it is at least as
    /// specific as the one before. git takes every `credential` entry that
    /// matches, in order, however specific.
    fn for_url<'a>(&'a self, section: &'a str, url: &gix::Url) -> Effective<'a> {
        let mut best: BTreeMap<String, Specificity> = BTreeMap::new();
        let mut effective = Effective::new();
        for entry in self.section(section) {
            let specificity = match &entry.subsection {
                None => Specificity::default(),
                Some(pattern) => match matches(pattern, url, section == "credential") {
                    Some(specificity) => specificity,
                    None => continue,
                },
            };
            let name = entry.name.to_ascii_lowercase();
            if section != "credential" {
                if best.get(&name).is_some_and(|before| specificity < *before) {
                    continue;
                }
                best.insert(name.clone(), specificity);
            }
            let values = effective.entry(name.clone()).or_default();
            let list = LISTS.contains(&(section, name.as_str()));
            if !list || entry.value.as_deref() == Some("") {
                values.clear();
            }
            if !list || entry.value.as_deref() != Some("") {
                values.push(entry);
            }
        }
        effective
    }

    /// Refuses the first setting or variable that applies to a fetch of
    /// `remote` from `target` and that Reef's own git code cannot honour.
    pub(super) fn check(
        &self,
        remote: &str,
        target: &Target,
        env: Env<'_>,
    ) -> Result<(), Unsupported> {
        let set = |name: &str| env(name).is_some_and(|value| !value.is_empty());
        let refuse = |name: &str| Err(Unsupported(name.to_owned()));
        // git reads `GIT_CONFIG_PARAMETERS` (`git -c`), and gitoxide does not.
        if set("GIT_CONFIG_PARAMETERS") {
            return refuse("GIT_CONFIG_PARAMETERS");
        }
        for entry in self.section("includeif") {
            let condition = entry.subsection.as_deref().unwrap_or_default();
            let known = ["gitdir:", "gitdir/i:", "onbranch:"];
            if !known.iter().any(|prefix| condition.starts_with(prefix)) {
                return Err(Unsupported(entry.key()));
            }
        }
        for (at, entry) in self.entries.iter().enumerate() {
            // Settings scoped to a URL are checked below.
            let applies = match entry.section.as_str() {
                "http" | "credential" => false,
                "ssh" => !target.is_http(),
                "remote" => entry
                    .subsection
                    .as_deref()
                    .is_none_or(|name| name == remote),
                _ => true,
            };
            if applies && !self.overridden(at) {
                check_one(entry)?;
            }
        }
        if !target.is_http() {
            return Ok(());
        }
        for name in [
            "GIT_SSL_NO_VERIFY",
            "GIT_SSL_CERT",
            "GIT_SSL_KEY",
            "GIT_SSL_CAPATH",
            "GIT_SSL_VERSION",
            "GIT_SSL_CIPHER_LIST",
            "GIT_PROXY_SSL_CERT",
            "GIT_PROXY_SSL_CAINFO",
            "GIT_HTTP_PROXY_AUTHMETHOD",
        ] {
            // git takes some of these by being there, empty or not.
            if env(name).is_some() {
                return refuse(name);
            }
        }
        self.check_url(remote, &target.url, env)
    }

    /// Refuses what applies to a connection to `url` and cannot be honoured.
    /// Asked of the remote's URL, and again of each URL a redirect moves it
    /// to.
    fn check_url(&self, remote: &str, url: &gix::Url, env: Env<'_>) -> Result<(), Unsupported> {
        for section in ["http", "credential"] {
            for entry in self.for_url(section, url).values().flatten() {
                check_one(entry)?;
            }
        }
        self.proxy(remote, url, env)?;
        if url.password().is_none() && netrc_names(url, env) {
            return Err(Unsupported("~/.netrc".to_owned()));
        }
        Ok(())
    }

    /// [`Config::check_url`], with the variables it reads as they are now.
    pub(super) fn url_check(self: &Arc<Self>, remote: &str, env: Env<'_>) -> CheckUrl {
        let read: HashMap<&str, OsString> = URL_VARIABLES
            .iter()
            .filter_map(|&name| Some((name, env(name)?)))
            .collect();
        let (config, remote) = (Arc::clone(self), remote.to_owned());
        Box::new(move |url| config.check_url(&remote, url, &|name| read.get(name).cloned()))
    }

    /// Whether git takes another setting in place of the one at `at`.
    fn overridden(&self, at: usize) -> bool {
        let entry = &self.entries[at];
        let written_again = self.entries[at + 1..].iter().any(|later| {
            later.section == entry.section
                && later.subsection == entry.subsection
                && later.name.eq_ignore_ascii_case(&entry.name)
        });
        // `fetch.fsckObjects` decides for a fetch wherever it is set.
        written_again
            || (entry.section == "transfer"
                && entry.name.eq_ignore_ascii_case("fsckobjects")
                && self.last("fetch", "fsckobjects").is_some())
    }

    /// Refuses any proxy that applies: the configuration's, else the
    /// environment's, which an empty setting and `no_proxy` turn off.
    fn proxy(&self, remote: &str, url: &gix::Url, env: Env<'_>) -> Result<(), Unsupported> {
        let http = self.for_url("http", url);
        let remote_proxy = self
            .section("remote")
            .filter(|entry| entry.subsection.as_deref() == Some(remote))
            .filter(|entry| entry.name.eq_ignore_ascii_case("proxy"))
            .last();
        let configured =
            remote_proxy.or_else(|| http.get("proxy").and_then(|values| values.last().copied()));
        if let Some(entry) = configured {
            return match entry.value.as_deref() {
                Some("") => Ok(()),
                _ => Err(Unsupported(entry.key())),
            };
        }
        let value = |name: &str| {
            env(name)
                .map(|value| value.to_string_lossy().into_owned())
                .filter(|value| !value.is_empty())
        };
        // curl reads `HTTP_PROXY` in no case.
        let names: &[&str] = if url.scheme == Scheme::Https {
            &["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"]
        } else {
            &["http_proxy", "all_proxy", "ALL_PROXY"]
        };
        let Some(name) = names.iter().find(|name| value(name).is_some()) else {
            return Ok(());
        };
        let host = url.host().unwrap_or_default().to_ascii_lowercase();
        let exempt = value("no_proxy")
            .or_else(|| value("NO_PROXY"))
            .is_some_and(|list| {
                list.split(',').map(str::trim).any(|entry| {
                    let entry = entry.trim_start_matches('.').to_ascii_lowercase();
                    entry == "*"
                        || (!entry.is_empty()
                            && (host == entry || host.ends_with(&format!(".{entry}"))))
                })
            });
        if exempt {
            Ok(())
        } else {
            Err(Unsupported((*name).to_owned()))
        }
    }

    /// The HTTP settings for `url`.
    pub(super) fn http(&self, url: &gix::Url, env: Env<'_>) -> Http {
        let effective = self.for_url("http", url);
        let last = |name: &str| effective.get(name).and_then(|values| values.last());
        let text = |name: &str| last(name).and_then(|entry| entry.value.clone());
        let variable = |name: &str| env(name).filter(|value| !value.is_empty());
        Http {
            extra_headers: effective
                .get("extraheader")
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.value.clone())
                .collect(),
            user_agent: variable("GIT_HTTP_USER_AGENT")
                .map(|value| value.to_string_lossy().into_owned())
                .or_else(|| text("useragent")),
            redirects: match last("followredirects") {
                None => Redirects::Initial,
                Some(entry) => match entry.value.as_deref() {
                    Some("initial") => Redirects::Initial,
                    value if boolean(value) => Redirects::Always,
                    _ => Redirects::Never,
                },
            },
            ca_info: variable("GIT_SSL_CAINFO")
                .map(PathBuf::from)
                .or_else(|| text("sslcainfo").map(|path| expand_home(&path, env))),
            no_redirect_to: ["http", "https"]
                .into_iter()
                .filter(|scheme| !self.allows_protocol(scheme, Asked::ByRedirect, env))
                .collect(),
        }
    }

    /// The credential settings for `url`.
    pub(super) fn credentials(&self, url: &gix::Url) -> Credentials {
        let effective = self.for_url("credential", url);
        let last = |name: &str| effective.get(name).and_then(|values| values.last());
        Credentials {
            helpers: effective
                .get("helper")
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.value.clone())
                .collect(),
            username: last("username").and_then(|entry| entry.value.clone()),
            use_http_path: last("usehttppath").is_some_and(|entry| boolean(entry.value.as_deref())),
        }
    }

    /// git's `fetch.unpackLimit`, else `transfer.unpackLimit`, else 100: a
    /// fetch of fewer objects is written loose. With 0 every fetch is, and a
    /// negative value counts as unset.
    pub(super) fn unpack_below(&self) -> Result<u64, Failure> {
        let limit = |section: &str| -> Result<Option<u64>, Failure> {
            let Some(value) = self.last(section, "unpacklimit") else {
                return Ok(None);
            };
            let number = gix::config::Integer::try_from(value.as_bytes().as_bstr())
                .ok()
                .and_then(|number| number.to_decimal())
                .ok_or_else(|| {
                    Failure::git(format!(
                        "fatal: bad numeric config value '{value}' for '{section}.unpacklimit': invalid unit"
                    ))
                })?;
            Ok(u64::try_from(number).ok())
        };
        // Both are read, so that git's refusal of either holds.
        let (fetch, transfer) = (limit("fetch")?, limit("transfer")?);
        Ok(match fetch.or(transfer).unwrap_or(100) {
            0 => u64::MAX,
            limit => limit,
        })
    }

    /// Whether `core.fsync`, or the older `core.fsyncObjectFiles`, asks for
    /// loose objects to be synced, which by default git does not.
    pub(super) fn syncs_loose_objects(&self) -> bool {
        let mut listed = false;
        for component in self.last("core", "fsync").unwrap_or_default().split(',') {
            match component.trim().to_ascii_lowercase().as_str() {
                "none" => listed = false,
                "loose-object" | "objects" | "committed" | "added" | "all" => listed = true,
                _ => {}
            }
        }
        listed
            || self
                .last("core", "fsyncobjectfiles")
                .is_some_and(|value| boolean(Some(value)))
    }

    /// Whether git would fetch over `scheme` at all.
    pub(super) fn allows_protocol(&self, scheme: &str, asked: Asked, env: Env<'_>) -> bool {
        if let Some(list) = env("GIT_ALLOW_PROTOCOL") {
            return list.to_string_lossy().split(':').any(|name| name == scheme);
        }
        let allow = self
            .last_of("protocol", scheme, "allow")
            .or_else(|| self.last("protocol", "allow"));
        match allow.map(str::to_ascii_lowercase).as_deref() {
            None | Some("always") => true,
            Some("user") => {
                asked == Asked::ByPerson
                    && env("GIT_PROTOCOL_FROM_USER")
                        .is_none_or(|value| boolean(Some(&value.to_string_lossy())))
            }
            Some(_) => false,
        }
    }
}

fn check_one(entry: &Entry) -> Result<(), Unsupported> {
    let name = entry.name.to_ascii_lowercase();
    let rule = TABLE
        .iter()
        .find(|(section, known, _)| *section == entry.section && *known == name)
        .map(|(_, _, rule)| *rule);
    let honoured = match rule {
        None => !GUARDED.contains(&entry.section.as_str()),
        Some(Rule::Followed | Rule::Harmless) => true,
        Some(Rule::Bool(only)) => boolean(entry.value.as_deref()) == only,
        Some(Rule::OneOf(values)) => entry
            .value
            .as_deref()
            .is_some_and(|value| values.iter().any(|one| value.eq_ignore_ascii_case(one))),
    };
    if honoured {
        Ok(())
    } else {
        Err(Unsupported(entry.key()))
    }
}

/// A git boolean; a name without `=` is true.
pub(super) fn boolean(value: Option<&str>) -> bool {
    value.is_none_or(|value| {
        ["true", "yes", "on", "1"]
            .iter()
            .any(|one| value.eq_ignore_ascii_case(one))
    })
}

fn expand_home(path: &str, env: Env<'_>) -> PathBuf {
    match (path.strip_prefix("~/"), env("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

/// Whether `~/.netrc`, which git's curl reads, has credentials for `url`'s
/// host.
fn netrc_names(url: &gix::Url, env: Env<'_>) -> bool {
    let Some(home) = env("HOME") else {
        return false;
    };
    let Ok(text) = std::fs::read_to_string(PathBuf::from(home).join(".netrc")) else {
        return false;
    };
    let words: Vec<&str> = text.split_whitespace().collect();
    words.contains(&"default")
        || words
            .windows(2)
            .any(|pair| pair[0] == "machine" && Some(pair[1]) == url.host())
}

/// How closely a URL-scoped setting matches, ordered as git orders it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Specificity {
    host: usize,
    path: usize,
    user: bool,
}

/// Whether `<section>.<pattern>.<name>` applies to `url`: the same scheme,
/// host (a `*` stands for one label) and port, the pattern's path a prefix
/// of the URL's by whole components, and its user, if it names one. With
/// `any_scheme`, a pattern may leave the scheme out, as git lets a
/// `credential.<pattern>` do.
fn matches(pattern: &str, url: &gix::Url, any_scheme: bool) -> Option<Specificity> {
    let (scheme, rest) = match pattern.split_once("://") {
        Some(split) => split,
        None if any_scheme => (url.scheme.as_str(), pattern),
        None => return None,
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (user, host) = match authority.rsplit_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, authority),
    };
    let default = |scheme: &str| match scheme {
        "https" => 443,
        "http" => 80,
        _ => 0,
    };
    let (host, port) = match host.rsplit_once(':') {
        Some((name, port)) if !port.ends_with(']') => (name, port.parse().ok()?),
        _ => (host, default(scheme)),
    };
    let same_scheme = scheme.eq_ignore_ascii_case(url.scheme.as_str());
    let url_port = url.port.unwrap_or_else(|| default(url.scheme.as_str()));
    let url_host = url.host()?;
    let labels = host.split('.').count() == url_host.split('.').count()
        && host
            .split('.')
            .zip(url_host.split('.'))
            .all(|(one, other)| one == "*" || one.eq_ignore_ascii_case(other));
    if !same_scheme || port != url_port || !labels {
        return None;
    }
    if user.is_some() && user != url.user() {
        return None;
    }
    let path = path.trim_end_matches('/');
    let url_path = String::from_utf8_lossy(&url.path);
    let url_path = url_path.trim_start_matches('/');
    let under = url_path
        .strip_prefix(path)
        .is_some_and(|rest| path.is_empty() || rest.is_empty() || rest.starts_with('/'));
    under.then(|| Specificity {
        host: host.len(),
        path: path.len() + 1,
        user: user.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> gix::Url {
        gix::url::parse(text).unwrap()
    }

    #[test]
    fn a_name_without_a_value_is_true() {
        let dir = tempfile::tempdir().unwrap();
        gix::init(dir.path()).unwrap();
        let config = dir.path().join(".git/config");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str("[http]\n\tsslVerify\n\tproxy = \n[transfer]\n\tfsckObjects");
        std::fs::write(&config, text).unwrap();
        let repo = gix::open_opts(dir.path(), gix::open::Options::isolated()).unwrap();
        let config = Config::of(&repo);
        let target = Target {
            url: url("https://example.com/r"),
            text: "https://example.com/r".to_owned(),
        };
        assert_eq!(
            config.check("origin", &target, &|_| None),
            Err(Unsupported("transfer.fsckObjects".to_owned()))
        );
    }

    #[test]
    fn a_scoped_setting_applies_to_the_urls_git_applies_it_to() {
        let at = url("https://git.example.com/team/repo.git");
        for pattern in [
            "https://git.example.com",
            "https://git.example.com/",
            "HTTPS://GIT.EXAMPLE.COM:443/team",
            "https://*.example.com/team/repo.git",
        ] {
            assert!(matches(pattern, &at, false).is_some(), "{pattern}");
        }
        for pattern in [
            "http://git.example.com",
            "https://example.com",
            "https://git.example.com:8443",
            "https://git.example.com/tea",
            "https://pat@git.example.com",
            "https://*.com",
            "git.example.com",
        ] {
            assert!(matches(pattern, &at, false).is_none(), "{pattern}");
        }
        assert!(
            matches("https://git.example.com/team", &at, false)
                > matches("https://*.example.com/team/repo.git", &at, false),
            "a longer host wins over a longer path"
        );
        assert!(matches("git.example.com", &at, true).is_some());
        assert!(matches("example.com", &at, true).is_none());
    }

    // git syncs packs by default and loose objects where `core.fsync` or the
    // older setting asks.
    #[test]
    fn loose_objects_are_synced_where_git_would() {
        for (text, synced) in [
            ("", false),
            ("fsync = pack,pack-metadata", false),
            ("fsync = loose-object", true),
            ("fsync = all", true),
            ("fsync = pack, Committed", true),
            ("fsync = objects,none", false),
            ("fsync = none,added", true),
            ("fsync = -loose-object", false),
            ("fsyncObjectFiles", true),
            ("fsyncObjectFiles = false", false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            gix::init(dir.path()).unwrap();
            let path = dir.path().join(".git/config");
            let held = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, format!("{held}[core]\n\t{text}\n")).unwrap();
            let repo = gix::open_opts(dir.path(), gix::open::Options::isolated()).unwrap();
            assert_eq!(Config::of(&repo).syncs_loose_objects(), synced, "{text:?}");
        }
    }
}
