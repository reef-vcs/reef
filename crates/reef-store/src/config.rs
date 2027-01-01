//! `config.toml` (ADR 0129 decision 15). Every section refuses keys it does
//! not know, and secrets are only ever paths to files.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::str::FromStr as _;
use std::time::Duration;

use hyper::Uri;
use hyper::http::uri::{Authority, Scheme};
use reef_error::{Classify, ErrorKind};
use rustls::pki_types::ServerName;
use serde::{Deserialize, Serialize};
use tokio_postgres::config::Host;

use crate::bucket::is_rewritable;

/// Every key `config.toml` accepts, by section. A test keeps this in step
/// with [`Config`].
pub const KEYS: &[(&str, &[&str])] = &[
    (
        "listen",
        &[
            "address",
            "trusted_proxies",
            "max_connections",
            "max_connections_per_address",
        ],
    ),
    ("tls", &["cert_file", "key_file", "generated_names"]),
    (
        "database",
        &[
            "url",
            "password_file",
            "tls",
            "plaintext_ok",
            "ca_file",
            "max_connections",
            "migrate_on_start",
        ],
    ),
    (
        "bucket",
        &[
            "endpoint",
            "region",
            "name",
            "prefix",
            "instance",
            "path_style",
            "access_key_id_file",
            "secret_access_key_file",
            "plaintext_ok",
            "ca_file",
        ],
    ),
    ("ops", &["address", "tls"]),
    ("signing", &["kek_files"]),
    ("ownership", &["instance", "system_identifier"]),
    ("shutdown", &["drain", "grace"]),
    (
        "quota",
        &[
            "unanchored_objects",
            "unanchored_bytes",
            "unanchored_edge_bytes",
            "partial_bytes",
        ],
    ),
];

/// The whole file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// `[listen]`.
    pub listen: ListenConfig,
    /// `[tls]`.
    pub tls: TlsConfig,
    /// `[database]`.
    pub database: DatabaseConfig,
    /// `[bucket]`.
    pub bucket: BucketConfig,
    /// `[ops]`.
    pub ops: OpsConfig,
    /// `[signing]`.
    pub signing: SigningConfig,
    /// `[ownership]`.
    pub ownership: OwnershipConfig,
    /// `[shutdown]`.
    pub shutdown: ShutdownConfig,
    /// `[quota]`.
    pub quota: QuotaConfig,
}

/// `[quota]`: what a repository may hold that no ref reaches (ADR 0129
/// decision 10). A repository's own `quota_*` columns stand in for the first
/// three. `PutObjects` is refused while a repository is at or over any.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct QuotaConfig {
    /// Objects no ref reaches.
    pub unanchored_objects: u64,
    /// The bytes of their encodings.
    pub unanchored_bytes: u64,
    /// The bytes of the ids they name, 32 each.
    pub unanchored_edge_bytes: u64,
    /// Bytes of partial uploads.
    pub partial_bytes: u64,
}

impl Default for QuotaConfig {
    fn default() -> Self {
        Self {
            unanchored_objects: 4_000_000,
            unanchored_bytes: 16 << 30,
            unanchored_edge_bytes: 256 << 20,
            partial_bytes: 1 << 30,
        }
    }
}

/// `[listen]`: the API listener, and what bounds its connections.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ListenConfig {
    /// `host:port`.
    pub address: String,
    /// The load balancers that send a PROXY protocol v2 header, by exact
    /// address. Any of them can claim any client address.
    pub trusted_proxies: Vec<IpAddr>,
    /// The most connections a replica holds.
    pub max_connections: usize,
    /// The most of them one client address holds; IPv6 counts by /64.
    pub max_connections_per_address: usize,
}

impl Default for ListenConfig {
    fn default() -> Self {
        Self {
            address: "0.0.0.0:7470".to_owned(),
            trusted_proxies: Vec::new(),
            max_connections: 4096,
            max_connections_per_address: 256,
        }
    }
}

/// `[tls]`: the listener's certificate. With neither file, the store makes an
/// identity of its own and keeps it sealed in the database.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TlsConfig {
    /// A PEM certificate chain.
    pub cert_file: Option<PathBuf>,
    /// Its PEM private key.
    pub key_file: Option<PathBuf>,
    /// DNS names and addresses the generated certificate names, besides
    /// `localhost` and `127.0.0.1`.
    pub generated_names: Vec<String>,
}

/// `[shutdown]`: how long a replica takes to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ShutdownConfig {
    /// How long it goes on accepting after it is told to stop, for a load
    /// balancer to stop sending.
    #[serde(with = "humantime_serde")]
    pub drain: Duration,
    /// How long the calls in flight then have before they are ended.
    #[serde(with = "humantime_serde")]
    pub grace: Duration,
}

impl Default for ShutdownConfig {
    fn default() -> Self {
        Self {
            drain: Duration::from_secs(5),
            grace: Duration::from_secs(20),
        }
    }
}

/// How the connection to Postgres is protected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DatabaseTls {
    /// TLS, with the server's certificate chain and host name verified.
    #[default]
    Require,
    /// Plaintext.
    Disable,
}

/// `[signing]`: the keys that seal the store's signing key in Postgres.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SigningConfig {
    /// Files of 32 random bytes. The first seals a new store's key, and is
    /// the one `key rewrap` moves every key to.
    pub kek_files: Vec<PathBuf>,
}

/// `[ownership]`: how this database is named in the ownership record.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct OwnershipConfig {
    /// The database's name in the record, in place of `database.url`'s
    /// `host:port/dbname`.
    pub instance: Option<String>,
    /// The cluster's system identifier, set only where the provider revokes
    /// `pg_control_system()`.
    pub system_identifier: Option<u64>,
}

/// `[database]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DatabaseConfig {
    /// A Postgres URL or keyword string, with no password.
    pub url: String,
    /// A file holding the password.
    pub password_file: Option<PathBuf>,
    /// `require` or `disable`. A Unix socket uses no TLS either way.
    pub tls: DatabaseTls,
    /// Accepts plaintext to a host that is not this machine.
    pub plaintext_ok: bool,
    /// Root certificates to trust for the server, in place of the system's.
    pub ca_file: Option<PathBuf>,
    /// The most pooled connections a replica holds, at least 2.
    pub max_connections: usize,
    /// Whether a replica brings the schema up to date as it starts.
    pub migrate_on_start: bool,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            password_file: None,
            tls: DatabaseTls::Require,
            plaintext_ok: false,
            ca_file: None,
            max_connections: 32,
            migrate_on_start: true,
        }
    }
}

/// `[bucket]`: an S3-compatible bucket the operator created.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BucketConfig {
    /// `https://host[:port]`, or `http://` on this machine or with
    /// `plaintext_ok`.
    pub endpoint: String,
    /// The region requests are signed for.
    pub region: String,
    /// The bucket's name.
    pub name: String,
    /// Prepended to every key, so one bucket can hold several stores.
    pub prefix: String,
    /// What the ownership record calls the bucket's address, in place of the
    /// endpoint's `host:port`. Set it where replicas reach one bucket by
    /// different addresses. `name` and `prefix` are recorded beside it either
    /// way.
    pub instance: Option<String>,
    /// `endpoint/name/key` when true, `name.endpoint/key` when false.
    pub path_style: bool,
    /// A file holding the access key id.
    pub access_key_id_file: PathBuf,
    /// A file holding the secret access key.
    pub secret_access_key_file: PathBuf,
    /// Accepts plaintext to a host that is not this machine.
    pub plaintext_ok: bool,
    /// Root certificates to trust for the endpoint, in place of the system's.
    pub ca_file: Option<PathBuf>,
}

impl Default for BucketConfig {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            region: "us-east-1".to_owned(),
            name: String::new(),
            prefix: String::new(),
            instance: None,
            path_style: true,
            access_key_id_file: PathBuf::new(),
            secret_access_key_file: PathBuf::new(),
            plaintext_ok: false,
            ca_file: None,
        }
    }
}

/// `[ops]`: the listener for health, readiness and metrics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct OpsConfig {
    /// Where it listens.
    pub address: SocketAddr,
    /// Serves TLS. Required off a loopback address.
    pub tls: bool,
}

impl Default for OpsConfig {
    fn default() -> Self {
        Self {
            address: SocketAddr::from(([127, 0, 0, 1], 9464)),
            tls: false,
        }
    }
}

/// Why a configuration is refused.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// The file is not TOML, or names a key the store does not know.
    #[error("the configuration does not parse at line {line}: {problem}")]
    Parse {
        /// The line at fault, from 1.
        line: usize,
        /// What is wrong there, without the input.
        problem: String,
    },
    /// A value cannot be used.
    #[error("{key}: {problem}")]
    Invalid {
        /// The `section.key` at fault.
        key: &'static str,
        /// What is wrong, and what to do.
        problem: String,
    },
}

impl Classify for ConfigError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}

fn invalid(key: &'static str, problem: impl Into<String>) -> ConfigError {
    ConfigError::Invalid {
        key,
        problem: problem.into(),
    }
}

/// `error` without the input: the parser's own rendering repeats the line at
/// fault and serde's message repeats a refused value, and either may be a
/// secret put here by mistake.
fn parse_error(text: &str, error: &toml::de::Error) -> ConfigError {
    let at = error.span().map_or(0, |span| span.start);
    let before = text.get(..at).unwrap_or_default();
    let line = before.matches('\n').count() + 1;
    let message = error.message();
    let mut problem = match message.rsplit_once(", expected ") {
        // An unknown field's message repeats only the key's name.
        Some((_, expected)) if !message.starts_with("unknown field ") => {
            format!("expected {expected}")
        }
        _ => message.to_owned(),
    };
    // The line at fault often starts with its key, but it may also be the
    // inside of a string, so only a name the store knows is repeated.
    let start = before.rfind('\n').map_or(0, |newline| newline + 1);
    let at_fault = text.get(start..).and_then(|rest| rest.lines().next());
    if let Some((key, _)) = at_fault.and_then(|line| line.split_once('='))
        && is_known_key(key.trim())
    {
        problem = format!("`{}`: {problem}", key.trim());
    }
    ConfigError::Parse { line, problem }
}

/// Whether `name` is a section of [`KEYS`], a key of one, or `section.key`.
fn is_known_key(name: &str) -> bool {
    KEYS.iter().any(|(section, keys)| {
        name == *section
            || keys.contains(&name)
            || name
                .split_once('.')
                .is_some_and(|(of, key)| of == *section && keys.contains(&key))
    })
}

/// S3's rules for a bucket's name, which also keep it from being read as more
/// than one path segment or one part of a host.
fn is_bucket_name(name: &str) -> bool {
    let inner = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    (3..=63).contains(&name.len())
        && name.chars().all(|c| inner(c) || c == '.' || c == '-')
        && name.starts_with(inner)
        && name.ends_with(inner)
        && !name.contains("..")
        && name.parse::<Ipv4Addr>().is_err()
}

/// Whether traffic to `host` stays on this machine. A name other than
/// `localhost` may resolve anywhere, so it does not count.
fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

impl Config {
    /// Reads a file's text. [`Config::validate`] then judges the values.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        toml::from_str(text).map_err(|error| parse_error(text, &error))
    }

    /// Refuses values the store cannot serve safely.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let port = self.listen.address.rsplit_once(':').map(|(_, port)| port);
        if port.is_none_or(|port| port.parse::<u16>().is_err()) {
            return Err(invalid("listen.address", "needs the form host:port"));
        }
        for (key, limit) in [
            ("listen.max_connections", self.listen.max_connections),
            (
                "listen.max_connections_per_address",
                self.listen.max_connections_per_address,
            ),
        ] {
            if limit == 0 {
                return Err(invalid(key, "is at least 1"));
            }
        }
        // Peers are matched by exact address, and none has this one.
        if self
            .listen
            .trusted_proxies
            .iter()
            .any(|proxy| proxy.to_canonical().is_unspecified())
        {
            return Err(invalid(
                "listen.trusted_proxies",
                "names each balancer by the address it connects from; 0.0.0.0 and :: match none",
            ));
        }
        self.tls.validate()?;
        self.database.validate()?;
        self.bucket.validate()?;
        if !self.ops.tls && !self.ops.address.ip().is_loopback() {
            return Err(invalid(
                "ops.address",
                "plaintext is served on a loopback address only; set ops.tls = true",
            ));
        }
        Ok(())
    }
}

impl TlsConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        if self.cert_file.is_some() != self.key_file.is_some() {
            return Err(invalid(
                "tls.cert_file",
                "and tls.key_file are set together, or neither is",
            ));
        }
        if let Some(name) = self
            .generated_names
            .iter()
            .find(|name| ServerName::try_from(name.as_str()).is_err())
        {
            return Err(invalid(
                "tls.generated_names",
                format!("{name:?} is no DNS name or IP address"),
            ));
        }
        Ok(())
    }
}

impl DatabaseConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        if self.url.is_empty() {
            return Err(invalid("database.url", "is required"));
        }
        // The parser that connects, so what is judged here is what is dialled:
        // a URL can name further hosts and addresses in its query.
        let url = tokio_postgres::Config::from_str(&self.url)
            .map_err(|error| invalid("database.url", error.to_string()))?;
        if url.get_password().is_some() {
            return Err(invalid(
                "database.url",
                "holds a password; secrets are read only from files",
            ));
        }
        if url.get_hosts().is_empty() && url.get_hostaddrs().is_empty() {
            return Err(invalid("database.url", "names no host"));
        }
        // Writes that wait for a standby that is gone hold half the pool, and
        // half of one connection is the only one there is.
        if self.max_connections < 2 {
            return Err(invalid(
                "database.max_connections",
                "is at least 2: commits that wait for a synchronous standby may hold half the \
                 pool, and reads need a connection that they cannot take",
            ));
        }
        // `hostaddr`, when given, is where the connection goes.
        let local = if url.get_hostaddrs().is_empty() {
            url.get_hosts().iter().all(|host| match host {
                Host::Tcp(name) => is_loopback_host(name),
                Host::Unix(_) => true,
            })
        } else {
            url.get_hostaddrs().iter().all(IpAddr::is_loopback)
        };
        if self.tls == DatabaseTls::Disable && !local && !self.plaintext_ok {
            return Err(invalid(
                "database.tls",
                "plaintext to another host needs database.plaintext_ok = true",
            ));
        }
        Ok(())
    }
}

/// Where the client connects: the one reading both the validation and the
/// client use.
#[derive(Debug)]
pub(crate) struct Endpoint {
    pub(crate) scheme: Scheme,
    /// The host and port dialled and sent as `Host`: `bucket.endpoint`'s, with
    /// the bucket's name before them when `path_style` is false.
    pub(crate) authority: Authority,
}

impl Endpoint {
    fn plaintext_off_host(&self) -> bool {
        self.scheme == Scheme::HTTP && !is_loopback_host(self.authority.host())
    }
}

impl BucketConfig {
    /// What the ownership record calls the bucket and prefix this
    /// configuration names, by which a copy of the store's files is told from
    /// them: `{address}/{name}/{prefix}`, the address being
    /// `bucket.instance` or else the endpoint's. Every store keeps it in its
    /// bucket, so its form does not change.
    pub(crate) fn home(&self) -> String {
        let address = self.instance.clone().unwrap_or_else(|| self.address());
        format!("{address}/{}/{}", self.name, self.prefix)
    }

    /// The endpoint's `host:port`: a name in lowercase, an IPv6 address in its
    /// shortest form, and the scheme's port where the endpoint names none.
    fn address(&self) -> String {
        let uri = Uri::from_str(&self.endpoint).ok();
        let Some((uri, host)) = uri.as_ref().and_then(|uri| Some((uri, uri.host()?))) else {
            return self.endpoint.clone();
        };
        let port = uri.port_u16().unwrap_or(match uri.scheme() {
            Some(scheme) if *scheme == Scheme::HTTP => 80,
            _ => 443,
        });
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        match bare.parse::<Ipv6Addr>() {
            Ok(address) => format!("[{address}]:{port}"),
            Err(_) => format!("{}:{port}", host.to_ascii_lowercase()),
        }
    }

    pub(crate) fn validate(&self) -> Result<Endpoint, ConfigError> {
        let uri = Uri::from_str(&self.endpoint)
            .map_err(|error| invalid("bucket.endpoint", error.to_string()))?;
        let (Some(scheme), Some(authority)) = (uri.scheme(), uri.authority()) else {
            return Err(invalid(
                "bucket.endpoint",
                "needs the form https://host[:port]",
            ));
        };
        if ![Scheme::HTTP, Scheme::HTTPS].contains(scheme)
            || authority.as_str().contains('@')
            || !matches!(uri.path(), "" | "/")
            || uri.query().is_some()
        {
            return Err(invalid(
                "bucket.endpoint",
                "needs the form https://host[:port], with no user, path or query",
            ));
        }
        // Before the host, which may hold the name.
        if !is_bucket_name(&self.name) {
            return Err(invalid(
                "bucket.name",
                "is 3 to 63 of a-z, 0-9, `.` and `-`, begins and ends with a letter or digit, \
                 has no `..`, and is not an IP address",
            ));
        }
        let authority = if self.path_style {
            authority.clone()
        } else {
            Authority::from_str(&format!("{}.{authority}", self.name))
                .map_err(|error| invalid("bucket.path_style", error.to_string()))?
        };
        let endpoint = Endpoint {
            scheme: scheme.clone(),
            authority,
        };
        if endpoint.plaintext_off_host() && !self.plaintext_ok {
            return Err(invalid(
                "bucket.endpoint",
                "http:// to another host needs bucket.plaintext_ok = true; with path_style = \
                 false the host is the bucket's name followed by the endpoint's",
            ));
        }
        if let Some(instance) = &self.instance
            && (instance.is_empty() || instance.contains('/'))
        {
            return Err(invalid(
                "bucket.instance",
                "names the bucket's address, with no `/`, or is left out",
            ));
        }
        if is_rewritable(&self.prefix) {
            return Err(invalid(
                "bucket.prefix",
                "starts with no `/` and has no `.` or `..` segment",
            ));
        }
        for (key, path) in [
            ("bucket.access_key_id_file", &self.access_key_id_file),
            (
                "bucket.secret_access_key_file",
                &self.secret_access_key_file,
            ),
        ] {
            if path.as_os_str().is_empty() {
                return Err(invalid(key, "is required"));
            }
        }
        Ok(endpoint)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn valid() -> Config {
        Config {
            listen: ListenConfig::default(),
            tls: TlsConfig::default(),
            database: DatabaseConfig {
                url: "postgresql://reef@localhost/reef".to_owned(),
                ..DatabaseConfig::default()
            },
            bucket: BucketConfig {
                endpoint: "https://s3.example.com".to_owned(),
                name: "reef".to_owned(),
                access_key_id_file: "/run/secrets/id".into(),
                secret_access_key_file: "/run/secrets/key".into(),
                ..BucketConfig::default()
            },
            ops: OpsConfig::default(),
            signing: SigningConfig::default(),
            ownership: OwnershipConfig::default(),
            shutdown: ShutdownConfig::default(),
            quota: QuotaConfig::default(),
        }
    }

    /// The `section.key` a configuration is refused for.
    fn refused(config: &Config) -> &'static str {
        match config.validate() {
            Err(ConfigError::Invalid { key, .. }) => key,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// The name is kept in every store's bucket, so these strings are fixed.
    #[test]
    fn the_name_a_record_holds_for_its_bucket() {
        let home = |endpoint: &str, prefix: &str| {
            let mut bucket = valid().bucket;
            endpoint.clone_into(&mut bucket.endpoint);
            prefix.clone_into(&mut bucket.prefix);
            bucket.home()
        };
        for (endpoint, prefix, name) in [
            ("https://s3.internal", "", "s3.internal:443/reef/"),
            ("https://s3.internal:443/", "", "s3.internal:443/reef/"),
            ("https://S3.Internal", "", "s3.internal:443/reef/"),
            ("http://s3.internal", "", "s3.internal:80/reef/"),
            ("http://127.0.0.1:7070", "", "127.0.0.1:7070/reef/"),
            ("http://[::1]:7070", "", "[::1]:7070/reef/"),
            ("https://[FD00:0:0:0:0:0:0:1]", "", "[fd00::1]:443/reef/"),
            // Two prefixes, as their keys are.
            ("https://s3.internal", "a", "s3.internal:443/reef/a"),
            ("https://s3.internal", "a/", "s3.internal:443/reef/a/"),
        ] {
            assert_eq!(home(endpoint, prefix), name, "{endpoint} {prefix:?}");
        }
        let mut bucket = valid().bucket;
        bucket.instance = Some("Store-Files".to_owned());
        bucket.prefix = "a/".to_owned();
        assert_eq!(bucket.home(), "Store-Files/reef/a/");
        bucket.path_style = false;
        bucket.instance = None;
        assert_eq!(bucket.home(), "s3.example.com:443/reef/a/");
    }

    #[test]
    fn a_bucket_instance_is_a_name_for_an_address() {
        let mut config = valid();
        for instance in ["", "files/reef", "http://s3.internal"] {
            config.bucket.instance = Some(instance.to_owned());
            assert_eq!(refused(&config), "bucket.instance", "{instance:?}");
        }
        config.bucket.instance = Some("s3.internal:443".to_owned());
        config.validate().unwrap();
    }

    #[test]
    fn keys_match_the_struct() {
        let mut full = valid();
        full.bucket.ca_file = Some("/ca.pem".into());
        full.bucket.instance = Some("production".to_owned());
        full.database.ca_file = Some("/ca.pem".into());
        full.database.password_file = Some("/run/secrets/pg".into());
        full.tls.cert_file = Some("/cert.pem".into());
        full.tls.key_file = Some("/key.pem".into());
        full.ownership = OwnershipConfig {
            instance: Some("production".to_owned()),
            system_identifier: Some(7),
        };
        let written = toml::Value::try_from(&full).unwrap();
        let in_struct: BTreeSet<String> = written
            .as_table()
            .unwrap()
            .iter()
            .flat_map(|(section, keys)| {
                keys.as_table()
                    .unwrap()
                    .keys()
                    .map(move |key| format!("{section}.{key}"))
            })
            .collect();
        let in_table: BTreeSet<String> = KEYS
            .iter()
            .flat_map(|(section, keys)| keys.iter().map(move |key| format!("{section}.{key}")))
            .collect();
        assert_eq!(in_table, in_struct);
    }

    #[test]
    fn a_pool_that_writes_could_take_whole_is_refused() {
        let mut config = valid();
        for connections in [0, 1] {
            config.database.max_connections = connections;
            let refused = config.validate().unwrap_err().to_string();
            assert!(refused.contains("database.max_connections"), "{refused}");
            assert!(refused.contains("at least 2"), "{refused}");
            assert!(refused.contains("reads"), "{refused}");
        }
        config.database.max_connections = 2;
        config.validate().unwrap();
    }

    #[test]
    fn an_unknown_key_is_refused() {
        for text in [
            "[database]\nurl = \"x\"\npassword = \"p\"",
            "[bucket]\nsecret_access_key = \"p\"",
            "[ops]\nadress = \"127.0.0.1:1\"",
            "[databse]\nurl = \"x\"",
        ] {
            assert!(
                matches!(Config::parse(text), Err(ConfigError::Parse { .. })),
                "{text}"
            );
        }
        Config::parse("[database]\nurl = \"x\"").unwrap();
    }

    #[test]
    fn plaintext_postgres_off_loopback_needs_plaintext_ok() {
        let mut config = valid();
        config.database.tls = DatabaseTls::Disable;
        for url in [
            "postgresql://reef@localhost/reef",
            "postgresql://reef@127.0.0.1:5432/reef",
            "postgresql://reef@[::1]/reef",
            "postgresql:///reef?host=/var/run/postgresql",
            "host=/tmp user=reef",
        ] {
            config.database.url = url.to_owned();
            config.validate().unwrap_or_else(|e| panic!("{url}: {e}"));
        }
        for url in [
            "postgresql://reef@db.internal/reef",
            "postgresql://reef@10.0.0.5/reef",
            "postgresql://reef@localhost/reef?host=db.internal",
            "postgresql://reef@localhost/reef?hostaddr=10.0.0.5",
            "host=localhost,db.internal user=reef",
        ] {
            config.database.url = url.to_owned();
            assert_eq!(refused(&config), "database.tls", "{url}");
            config.database.plaintext_ok = true;
            config.validate().unwrap();
            config.database.plaintext_ok = false;
            config.database.tls = DatabaseTls::Require;
            config.validate().unwrap();
            config.database.tls = DatabaseTls::Disable;
        }
    }

    #[test]
    fn a_database_url_with_a_password_or_no_host_is_refused() {
        let mut config = valid();
        for url in [
            "postgresql://reef:hunter2@localhost/reef",
            "postgresql://reef@localhost/reef?password=hunter2",
            "user=reef dbname=reef",
            "",
        ] {
            config.database.url = url.to_owned();
            assert_eq!(refused(&config), "database.url", "{url}");
        }
    }

    #[test]
    fn an_http_bucket_off_loopback_needs_plaintext_ok() {
        let mut config = valid();
        for endpoint in [
            "http://localhost:7070",
            "http://127.0.0.1:7070",
            "http://[::1]:7070",
            "https://s3.example.com",
        ] {
            config.bucket.endpoint = endpoint.to_owned();
            config
                .validate()
                .unwrap_or_else(|e| panic!("{endpoint}: {e}"));
        }
        config.bucket.endpoint = "http://s3.internal:7070".to_owned();
        assert_eq!(refused(&config), "bucket.endpoint");
        config.bucket.plaintext_ok = true;
        config.validate().unwrap();
        for endpoint in [
            "s3.example.com",
            "ftp://s3.example.com",
            "https://localhost@s3.example.com",
            "https://s3.example.com/path",
            "https://s3.example.com?x=1",
        ] {
            config.bucket.endpoint = endpoint.to_owned();
            assert_eq!(refused(&config), "bucket.endpoint", "{endpoint}");
        }
    }

    #[test]
    fn a_virtual_hosted_http_bucket_needs_plaintext_ok() {
        let mut config = valid();
        config.bucket.path_style = false;
        for endpoint in ["http://127.0.0.1:7070", "http://localhost:7070"] {
            config.bucket.endpoint = endpoint.to_owned();
            assert_eq!(refused(&config), "bucket.endpoint", "{endpoint}");
            config.bucket.plaintext_ok = true;
            config.validate().unwrap();
            config.bucket.plaintext_ok = false;
        }
    }

    #[test]
    fn a_bucket_name_s3_would_not_accept_is_refused() {
        let mut config = valid();
        let longest = "a".repeat(63);
        for name in ["abc", "reef-store.example-1", longest.as_str()] {
            config.bucket.name = name.to_owned();
            config.validate().unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        let too_long = "a".repeat(64);
        for name in [
            "evil.example:80?x=",
            "ab",
            too_long.as_str(),
            "Reef",
            "a_b",
            "-reef",
            "reef-",
            ".reef",
            "a..b",
            "10.0.0.1",
        ] {
            config.bucket.name = name.to_owned();
            assert_eq!(refused(&config), "bucket.name", "{name}");
        }
    }

    #[test]
    fn a_parse_error_names_the_line_and_the_key_without_the_input() {
        for (text, key) in [
            (
                "[bucket]\nsecret_access_key = \"hunter2\"",
                "secret_access_key",
            ),
            ("[bucket]\nplaintext_ok = \"hunter2\"", "plaintext_ok"),
            ("[database]\ntls = \"hunter2\"", "tls"),
            ("[ops]\naddress = \"hunter2\"", "address"),
            ("[bucket]\nname = \"a\" hunter2", ""),
            ("[bucket]\nhunter2", ""),
            ("[bucket]\nname = \"\"\"\nhunter2= \\q\"\"\"", ""),
            // The line at fault starts with the end of a string.
            (
                "bucket = { name = \"\"\"\nhunter2\"\"\", plaintext_ok = 5 }",
                "",
            ),
            ("bucket.plaintext_ok = \"hunter2\"", "bucket.plaintext_ok"),
        ] {
            let error = Config::parse(text).unwrap_err();
            for rendered in [error.to_string(), format!("{error:?}")] {
                assert!(!rendered.contains("hunter2"), "{rendered}");
            }
            let shown = error.to_string();
            assert!(shown.contains("line "), "{shown}");
            assert!(shown.contains(key), "{shown} should name {key}");
        }
    }

    #[test]
    fn a_bucket_name_prefix_or_credential_file_that_cannot_be_used_is_refused() {
        for (key, change) in [
            (
                "bucket.name",
                (|b: &mut BucketConfig| b.name = String::new()) as fn(&mut BucketConfig),
            ),
            ("bucket.name", |b| b.name = "a/b".to_owned()),
            ("bucket.prefix", |b| b.prefix = "/a/".to_owned()),
            ("bucket.prefix", |b| b.prefix = "a/../b/".to_owned()),
            ("bucket.access_key_id_file", |b| {
                b.access_key_id_file = PathBuf::new();
            }),
            ("bucket.secret_access_key_file", |b| {
                b.secret_access_key_file = PathBuf::new();
            }),
        ] {
            let mut config = valid();
            change(&mut config.bucket);
            assert_eq!(refused(&config), key);
        }
    }

    #[test]
    fn a_listener_or_certificate_that_cannot_be_read_is_refused() {
        let mut config = valid();
        config.listen.address = "localhost".to_owned();
        assert_eq!(refused(&config), "listen.address");
        config.listen.address = "[::1]:7470".to_owned();
        config.validate().unwrap();
        config.tls.cert_file = Some("/cert.pem".into());
        assert_eq!(refused(&config), "tls.cert_file");
        config.tls.cert_file = None;
        config.tls.generated_names = vec!["store.example".to_owned(), "10.0.0.5".to_owned()];
        config.validate().unwrap();
        config.tls.generated_names.push("not a name".to_owned());
        assert_eq!(refused(&config), "tls.generated_names");
    }

    /// The `toml` blocks of `markdown`, in order.
    fn toml_blocks(markdown: &str) -> Vec<String> {
        markdown
            .split("```toml\n")
            .skip(1)
            .map(|rest| rest.split("```").next().unwrap_or_default().to_owned())
            .collect()
    }

    /// What an operator copies from the README starts a store: every key that
    /// has no usable default is in it.
    #[test]
    fn the_readme_holds_a_whole_configuration() {
        let blocks = toml_blocks(include_str!("../README.md"));
        let whole = Config::parse(&blocks[0]).unwrap();
        whole.validate().unwrap();
        assert!(!whole.signing.kek_files.is_empty(), "init needs a KEK file");
        assert!(
            whole.database.password_file.is_some(),
            "secrets are only ever files"
        );
        assert!(
            whole.listen.address.starts_with("127.0.0.1:"),
            "serve refuses the default"
        );
        for block in &blocks[1..] {
            Config::parse(block).unwrap();
        }
    }

    #[test]
    fn a_trusted_proxy_that_names_no_peer_is_refused() {
        for unspecified in ["0.0.0.0", "::", "::ffff:0.0.0.0"] {
            let mut config = valid();
            config.listen.trusted_proxies = vec![unspecified.parse().unwrap()];
            assert_eq!(refused(&config), "listen.trusted_proxies", "{unspecified}");
        }
    }

    #[test]
    fn plaintext_ops_off_loopback_is_refused() {
        let mut config = valid();
        config.validate().unwrap();
        config.ops.address = "0.0.0.0:9464".parse().unwrap();
        assert_eq!(refused(&config), "ops.address");
        config.ops.tls = true;
        config.validate().unwrap();
    }
}
