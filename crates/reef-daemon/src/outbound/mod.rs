//! The one way out of the daemon (R3.40, ADR 0119), shared with R3.46: a
//! URL is parsed against a host allowlist, its name is resolved once, every
//! answer is checked for a public unicast address, and the connection tries
//! the checked addresses in order until one connects. No proxy variable is
//! read, no redirect is followed, and nothing of the answer's body or
//! headers is returned.
//!
//! Push is the first caller: the four push services, port 443, never a
//! private address. R3.46 widens [`Hosts`] with a webhook policy: the one
//! host a `[[webhooks]]` URL names, `https` or `http` to loopback, any
//! port, and private addresses only when the entry allows them.

pub(crate) mod address;

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rustls::ClientConfig;

/// The daemon does not post to a URL longer than this.
const MAX_URL: usize = 1_024;
/// A name resolves within this; a slow resolver is no route.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// Which hosts a policy allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hosts {
    /// The four push services: `fcm.googleapis.com`,
    /// `updates.push.services.mozilla.com`, and any name under
    /// `push.apple.com` or `notify.windows.com`.
    Push,
    /// The one host a `[[webhooks]]` URL names: the operator wrote it in
    /// `config.toml`.
    Webhook,
}

/// What an outbound request may reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Policy {
    /// The allowed host names.
    pub hosts: Hosts,
    /// Whether loopback and private addresses are allowed. Push never does.
    pub allow_private: bool,
}

impl Policy {
    /// Push's policy: the four services, public addresses only.
    pub(crate) const PUSH: Policy = Policy {
        hosts: Hosts::Push,
        allow_private: false,
    };

    /// A webhook entry's policy: its URL's host, and private and
    /// carrier-grade NAT addresses only when `allow_private`.
    pub(crate) const fn webhook(allow_private: bool) -> Policy {
        Policy {
            hosts: Hosts::Webhook,
            allow_private,
        }
    }
}

/// A checked destination: the addresses the connection may go to, and the
/// name the certificate is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    /// Every checked address, one per answer, in the resolver's order and
    /// all on the same port: 443 but in a test. The first that connects is
    /// the exchange, so an unreachable first family is no failure.
    pub addrs: Vec<SocketAddr>,
    /// The host as the URL names it, an IPv6 literal without brackets, and
    /// the name the certificate is for.
    pub host: String,
    /// The `Host` header: `host`, bracketed for IPv6, with `:port` unless
    /// the scheme's default.
    pub host_header: String,
    /// `scheme://host[:port]`: the VAPID JWT's `aud` for push.
    pub origin: String,
    /// The path and query.
    pub path: String,
    /// Whether the exchange is over TLS.
    pub tls: bool,
}

/// Why a URL was refused. A refusal never names an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// Not `https://`.
    Scheme,
    /// A port other than 443.
    Port,
    /// A user or a password.
    User,
    /// A fragment.
    Fragment,
    /// Longer than [`MAX_URL`] bytes.
    Length,
    /// A host the policy does not allow, or not a DNS name.
    Host,
    /// A name with no answer, or an answer that is not allowed.
    Address,
    /// A private or carrier-grade NAT address when the policy does not
    /// allow private addresses.
    Private,
}

impl Refused {
    /// The `PUSH_ENDPOINT_REFUSED` `check` value.
    pub(crate) fn check(self) -> &'static str {
        match self {
            Refused::Scheme => "scheme",
            Refused::Port => "port",
            Refused::User => "user",
            Refused::Fragment => "fragment",
            Refused::Length => "length",
            Refused::Host => "host",
            Refused::Address => "address",
            Refused::Private => "private",
        }
    }
}

/// The resolver and TLS roots one sender uses. Production reads the
/// operating system's roots once; tests replace both.
#[cfg(any(test, feature = "testing"))]
pub(crate) type Resolver = Arc<dyn Fn(&str) -> Vec<IpAddr> + Send + Sync>;

pub(crate) struct Transport {
    pub(crate) config: Mutex<Option<Arc<ClientConfig>>>,
    /// A test's resolver, replacing the system's.
    #[cfg(any(test, feature = "testing"))]
    pub resolver: Option<Resolver>,
    /// A test's roots, replacing the operating system's.
    #[cfg(any(test, feature = "testing"))]
    pub roots: Option<Arc<ClientConfig>>,
    /// A test's permission for loopback and private addresses. Push's
    /// policy is never private; this exists so a test server on loopback
    /// can answer.
    #[cfg(any(test, feature = "testing"))]
    pub allow_private: bool,
    /// A test server's port, replacing 443.
    #[cfg(any(test, feature = "testing"))]
    pub port: Option<u16>,
}

impl Default for Transport {
    fn default() -> Transport {
        Transport {
            config: Mutex::new(None),
            #[cfg(any(test, feature = "testing"))]
            resolver: None,
            #[cfg(any(test, feature = "testing"))]
            roots: None,
            #[cfg(any(test, feature = "testing"))]
            allow_private: false,
            #[cfg(any(test, feature = "testing"))]
            port: None,
        }
    }
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transport").finish_non_exhaustive()
    }
}

/// A test's transport: the resolver and roots it chose, and the loopback
/// port its server answers on.
#[cfg(any(test, feature = "testing"))]
pub(crate) fn transport_for_test(
    resolver: Resolver,
    roots: Arc<ClientConfig>,
    allow_private: bool,
    port: u16,
) -> Transport {
    Transport {
        resolver: Some(resolver),
        roots: Some(roots),
        allow_private,
        port: Some(port),
        ..Transport::default()
    }
}

impl Transport {
    /// The TLS configuration: a test's roots, or the operating system's,
    /// built once.
    pub(crate) fn tls(&self) -> Result<Arc<ClientConfig>, SendError> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(roots) = &self.roots {
            return Ok(Arc::clone(roots));
        }
        let mut held = self.config.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(config) = held.as_ref() {
            return Ok(Arc::clone(config));
        }
        let config = reef_client::http::os_roots().map_err(SendError::new)?;
        *held = Some(Arc::clone(&config));
        Ok(config)
    }

    async fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, Refused> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(resolver) = &self.resolver {
            return Ok(resolver(host));
        }
        let lookup = tokio::net::lookup_host((host, 443));
        let addrs = tokio::time::timeout(RESOLVE_TIMEOUT, lookup)
            .await
            .map_err(|_| Refused::Address)?
            .map_err(|_| Refused::Address)?;
        Ok(addrs.map(|addr| addr.ip()).collect())
    }

    fn private_allowed(&self, policy: Policy) -> bool {
        policy.allow_private || self.test_private_allowed()
    }

    /// Whether a test's transport admits every address, as push's tests
    /// need for their loopback server.
    fn test_private_allowed(&self) -> bool {
        #[cfg(any(test, feature = "testing"))]
        {
            self.allow_private
        }
        #[cfg(not(any(test, feature = "testing")))]
        {
            false
        }
    }
}

/// Whether a URL names `https` or `http`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scheme {
    Https,
    Http,
}

impl Scheme {
    fn default_port(self) -> u16 {
        match self {
            Scheme::Https => 443,
            Scheme::Http => 80,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Scheme::Https => "https",
            Scheme::Http => "http",
        }
    }
}

/// The host a URL names: a DNS name (or `localhost`) or an IP literal.
#[derive(Clone, Debug, PartialEq, Eq)]
enum HostPart {
    Name(String),
    Ip(IpAddr),
}

/// A URL split into its scheme, host, port and path, before the policy.
struct Parts {
    scheme: Scheme,
    host: HostPart,
    port: Option<u16>,
    path: String,
}

impl Parts {
    /// The host as [`Target::host`] names it: an IPv6 literal without
    /// brackets.
    fn host(&self) -> String {
        match &self.host {
            HostPart::Name(name) => name.clone(),
            HostPart::Ip(ip) => ip.to_string(),
        }
    }

    /// Whether the URL's host is a loopback host: `localhost` or an IP
    /// literal for which `is_loopback` holds. `::ffff:127.0.0.1` is not one.
    fn is_loopback_host(&self) -> bool {
        match &self.host {
            HostPart::Name(name) => name == "localhost",
            HostPart::Ip(IpAddr::V4(ip)) => ip.is_loopback(),
            HostPart::Ip(IpAddr::V6(ip)) => ip.is_loopback(),
        }
    }

    /// The `Host` header's value: bracketed for IPv6, with `:port` unless
    /// the URL names the scheme's default port or none.
    fn host_header(&self) -> String {
        let host = match &self.host {
            HostPart::Name(name) => name.clone(),
            HostPart::Ip(IpAddr::V4(ip)) => ip.to_string(),
            HostPart::Ip(IpAddr::V6(ip)) => format!("[{ip}]"),
        };
        match self.port {
            Some(port) if port != self.scheme.default_port() => format!("{host}:{port}"),
            _ => host,
        }
    }
}

fn split(url: &str) -> Result<Parts, Refused> {
    if url.len() > MAX_URL {
        return Err(Refused::Length);
    }
    if url
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte == b' ')
    {
        return Err(Refused::Scheme);
    }
    let (scheme, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (Scheme::Https, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (Scheme::Http, rest)
    } else {
        return Err(Refused::Scheme);
    };
    if rest.contains('#') {
        return Err(Refused::Fragment);
    }
    let (authority, path) = match rest.find(['/', '?']) {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, "/"),
    };
    if authority.contains('@') {
        return Err(Refused::User);
    }
    if authority.is_empty() {
        return Err(Refused::Host);
    }
    let (host, port) = split_authority(authority)?;
    let path = if path.starts_with('?') {
        format!("/{path}")
    } else {
        path.to_owned()
    };
    Ok(Parts {
        scheme,
        host,
        port,
        path,
    })
}

/// The host and optional port of a URL's authority. A bracketed IPv6
/// literal is read before any port.
fn split_authority(authority: &str) -> Result<(HostPart, Option<u16>), Refused> {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((inside, after)) = rest.split_once(']') else {
            return Err(Refused::Host);
        };
        let ip: std::net::Ipv6Addr = inside.parse().map_err(|_| Refused::Host)?;
        let port = if after.is_empty() {
            None
        } else if let Some(text) = after.strip_prefix(':') {
            Some(parse_port(text)?)
        } else {
            return Err(Refused::Host);
        };
        return Ok((HostPart::Ip(IpAddr::V6(ip)), port));
    }
    if authority.matches(':').count() > 1 {
        return Err(Refused::Host);
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(parse_port(port)?)),
        None => (authority, None),
    };
    if host.is_empty() {
        return Err(Refused::Host);
    }
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        return Ok((HostPart::Ip(IpAddr::V4(ip)), port));
    }
    if host == "localhost" {
        return Ok((HostPart::Name(host.to_owned()), port));
    }
    if host.ends_with('.')
        || host != host.to_ascii_lowercase()
        || !host.contains('.')
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        || host
            .split('.')
            .any(|label| label.is_empty() || label.starts_with('-') || label.ends_with('-'))
    {
        return Err(Refused::Host);
    }
    Ok((HostPart::Name(host.to_owned()), port))
}

fn parse_port(text: &str) -> Result<u16, Refused> {
    text.parse::<u16>().map_err(|_| Refused::Port)
}

/// Whether `host` is one the policy allows; a label boundary, so
/// `xpush.apple.com` and `push.apple.com.example` fail.
fn allowed(host: &str, hosts: Hosts) -> bool {
    match hosts {
        Hosts::Push => {
            matches!(
                host,
                "fcm.googleapis.com" | "updates.push.services.mozilla.com"
            ) || under(host, "push.apple.com")
                || under(host, "notify.windows.com")
        }
        Hosts::Webhook => true,
    }
}

fn under(host: &str, base: &str) -> bool {
    host.strip_suffix(base)
        .is_some_and(|label| label.is_empty() || label.ends_with('.'))
        && host.len() > base.len()
}

/// The syntax checks of a webhook URL, without a lookup: `config.rs`'s
/// `validate` calls it.
pub(crate) fn check_webhook_url(url: &str) -> Result<(), Refused> {
    let parts = split(url)?;
    check_webhook_parts(&parts)
}

/// `scheme://host[:port]`, never the URL's path or query: what logs and
/// daemon status show of a `[[webhooks]]` entry.
pub(crate) fn webhook_address(url: &str) -> Result<String, Refused> {
    let parts = split(url)?;
    Ok(format!(
        "{}://{}",
        parts.scheme.as_str(),
        parts.host_header()
    ))
}

/// The webhook policy's checks on a URL that need no lookup: `http` only
/// to a loopback host, and a port of 1 to 65535.
fn check_webhook_parts(parts: &Parts) -> Result<(), Refused> {
    if parts.scheme == Scheme::Http && !parts.is_loopback_host() {
        return Err(Refused::Scheme);
    }
    if parts.port == Some(0) {
        return Err(Refused::Port);
    }
    Ok(())
}

/// The port a target connects on: the URL's port when it names one, else a
/// test's, else the scheme's default.
fn target_port(parts: &Parts, transport: &Transport) -> u16 {
    #[cfg(not(any(test, feature = "testing")))]
    let _ = transport;
    #[cfg(any(test, feature = "testing"))]
    let test = transport.port;
    #[cfg(not(any(test, feature = "testing")))]
    let test = None;
    parts
        .port
        .or(test)
        .unwrap_or_else(|| parts.scheme.default_port())
}

/// Parses and checks `url` at subscription and again at send: the policy's
/// host, scheme, port and address rules, one DNS lookup, and every answer
/// admitted by class.
pub(crate) async fn parse(
    url: &str,
    policy: &Policy,
    transport: &Transport,
) -> Result<Target, Refused> {
    let parts = split(url)?;
    match policy.hosts {
        Hosts::Push => parse_push(parts, policy, transport).await,
        Hosts::Webhook => parse_webhook(parts, policy, transport).await,
    }
}

async fn parse_push(
    parts: Parts,
    policy: &Policy,
    transport: &Transport,
) -> Result<Target, Refused> {
    if parts.scheme != Scheme::Https {
        return Err(Refused::Scheme);
    }
    if parts.port.is_some_and(|port| port != 443) {
        return Err(Refused::Port);
    }
    let HostPart::Name(host) = &parts.host else {
        return Err(Refused::Host);
    };
    if !allowed(host, Hosts::Push) {
        return Err(Refused::Host);
    }
    let answers = transport.resolve(host).await?;
    if !address::all_public(&answers) && !transport.private_allowed(*policy) {
        return Err(Refused::Address);
    }
    if answers.is_empty() {
        return Err(Refused::Address);
    }
    let host = parts.host();
    let host_header = parts.host_header();
    let origin = format!("https://{host}");
    let port = target_port(&parts, transport);
    Ok(Target {
        addrs: answers
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect(),
        host,
        host_header,
        origin,
        path: parts.path,
        tls: true,
    })
}

async fn parse_webhook(
    parts: Parts,
    policy: &Policy,
    transport: &Transport,
) -> Result<Target, Refused> {
    check_webhook_parts(&parts)?;
    let answers = match &parts.host {
        HostPart::Name(name) if name == "localhost" => vec![
            IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        ],
        HostPart::Ip(ip) => vec![*ip],
        HostPart::Name(name) => transport.resolve(name).await?,
    };
    if answers.is_empty() {
        return Err(Refused::Address);
    }
    let loopback_host = parts.is_loopback_host();
    if !transport.test_private_allowed() {
        for ip in &answers {
            match address::class(*ip) {
                address::Class::Public => {}
                address::Class::Loopback if loopback_host => {}
                address::Class::Private if policy.allow_private => {}
                address::Class::Private => return Err(Refused::Private),
                address::Class::Loopback | address::Class::Never => return Err(Refused::Address),
            }
        }
    }
    let host = parts.host();
    let host_header = parts.host_header();
    let origin = format!("{}://{host_header}", parts.scheme.as_str());
    let port = target_port(&parts, transport);
    Ok(Target {
        addrs: answers
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect(),
        host,
        host_header,
        origin,
        path: parts.path,
        tls: parts.scheme == Scheme::Https,
    })
}

/// How many bytes of an answer are read and dropped.
pub(crate) const MAX_RESPONSE: usize = 4 << 10;
/// One message's whole exchange.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(10);

/// Posts `body` to `target`, with `headers`, and reads at most
/// [`MAX_RESPONSE`] bytes within `timeout`. TLS when `target.tls`, else
/// plain TCP.
pub(crate) async fn post(
    target: &Target,
    headers: &[(String, String)],
    body: &[u8],
    transport: &Transport,
    timeout: Duration,
) -> Result<reef_client::http::Answer, SendError> {
    let request = reef_client::http::Request {
        method: "POST",
        host_header: &target.host_header,
        path: &target.path,
        headers,
        body: Some(body),
        max_response: MAX_RESPONSE,
    };
    let sent = if target.tls {
        let config = transport.tls()?;
        reef_client::http::send(
            &target.addrs,
            Some(&target.host),
            Some(config),
            &request,
            timeout,
        )
        .await
    } else {
        reef_client::http::send(&target.addrs, None, None, &request, timeout).await
    };
    sent.map_err(|error| SendError::new(error.problem))
}

/// An exchange that gave no answer: a timeout, no route, or a TLS error.
#[derive(Debug, thiserror::Error)]
#[error("{problem}")]
pub(crate) struct SendError {
    /// What went wrong, without an address or a body.
    pub problem: String,
}

impl SendError {
    fn new(problem: impl Into<String>) -> SendError {
        SendError {
            problem: problem.into(),
        }
    }
}

/// What an answer means for a subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// A 2xx: done.
    Accepted,
    /// 404 or 410: the subscription is gone.
    Gone,
    /// 429: wait this long, at most an hour.
    Slow(Duration),
    /// Anything else, a 5xx and a 3xx included: failing.
    Failing,
}

/// A 429 asks for at least this long: `Retry-After: 0` is not "retry now".
pub(crate) const SLOW_MIN: Duration = Duration::from_secs(1);
/// A 429 asks for at most this long.
pub(crate) const SLOW_MAX: Duration = Duration::from_hours(1);

/// The one table for every status (S-420): 2xx is done, 404 and 410 end the
/// subscription, 429 waits its `Retry-After` within [`SLOW_MIN`] and
/// [`SLOW_MAX`], and every other status, redirects included, fails.
pub(crate) fn classify(status: u16, retry_after: Option<Duration>) -> Verdict {
    match status {
        200..=299 => Verdict::Accepted,
        404 | 410 => Verdict::Gone,
        429 => Verdict::Slow(
            retry_after
                .unwrap_or(Duration::from_mins(1))
                .clamp(SLOW_MIN, SLOW_MAX),
        ),
        _ => Verdict::Failing,
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;

    fn transport(addrs: Vec<IpAddr>) -> Transport {
        Transport {
            resolver: Some(Arc::new(move |_| addrs.clone())),
            ..Transport::default()
        }
    }

    async fn refused(url: &str) -> Refused {
        parse(
            url,
            &Policy::PUSH,
            &transport(vec!["8.8.8.8".parse().unwrap()]),
        )
        .await
        .err()
        .unwrap()
    }

    #[tokio::test]
    async fn each_vendor_endpoint_parses() {
        for (url, host) in [
            ("https://fcm.googleapis.com/wp/abc", "fcm.googleapis.com"),
            (
                "https://updates.push.services.mozilla.com/wpush/v2/abc",
                "updates.push.services.mozilla.com",
            ),
            ("https://web.push.apple.com/QGabc", "web.push.apple.com"),
            (
                "https://wns2-par02p.notify.windows.com/w/?token=abc",
                "wns2-par02p.notify.windows.com",
            ),
        ] {
            let target = parse(
                url,
                &Policy::PUSH,
                &transport(vec!["8.8.8.8".parse().unwrap()]),
            )
            .await
            .unwrap();
            assert_eq!(target.host, host);
            assert_eq!(target.origin, format!("https://{host}"));
            assert_eq!(target.addrs.len(), 1);
            assert_eq!(target.addrs[0].port(), 443);
        }
    }

    // Review: every checked answer is kept, on the one port, so an
    // unreachable first family is no failure.
    #[tokio::test]
    async fn every_checked_answer_is_a_target_address() {
        let a: IpAddr = "8.8.8.8".parse().unwrap();
        let b: IpAddr = "1.1.1.1".parse().unwrap();
        let target = parse(
            "https://fcm.googleapis.com/x",
            &Policy::PUSH,
            &transport(vec![a, b]),
        )
        .await
        .unwrap();
        assert_eq!(
            target.addrs,
            [SocketAddr::new(a, 443), SocketAddr::new(b, 443)]
        );
    }

    #[tokio::test]
    async fn refused_urls() {
        assert_eq!(
            refused("http://fcm.googleapis.com/x").await,
            Refused::Scheme
        );
        assert_eq!(
            refused("https://fcm.googleapis.com:8443/x").await,
            Refused::Port
        );
        assert_eq!(
            refused("https://user@fcm.googleapis.com/x").await,
            Refused::User
        );
        assert_eq!(
            refused("https://fcm.googleapis.com/x#f").await,
            Refused::Fragment
        );
        assert_eq!(refused("https://1.2.3.4/x").await, Refused::Host);
        assert_eq!(
            refused("https://fcm.googleapis.com./x").await,
            Refused::Host
        );
        assert_eq!(refused("https://FCM.googleapis.com/x").await, Refused::Host);
        assert_eq!(
            refused("https://fcm.googleapis.com.evil/x").await,
            Refused::Host
        );
        assert_eq!(
            refused("https://evilfcm.googleapis.com/x").await,
            Refused::Host
        );
        assert_eq!(refused("https://xpush.apple.com/x").await, Refused::Host);
        assert_eq!(
            refused("https://evilpush.apple.com.example/x").await,
            Refused::Host
        );
        let long = format!("https://fcm.googleapis.com/{}", "a".repeat(MAX_URL));
        assert_eq!(refused(&long).await, Refused::Length);
        // Exactly 1,024 bytes parses; one more is refused.
        let at_limit = format!(
            "https://fcm.googleapis.com/{}",
            "a".repeat(MAX_URL - "https://fcm.googleapis.com/".len())
        );
        assert_eq!(at_limit.len(), MAX_URL);
        assert!(
            parse(
                &at_limit,
                &Policy::PUSH,
                &transport(vec!["8.8.8.8".parse().unwrap()])
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn one_private_answer_refuses_the_name() {
        let mut both = transport(vec![
            "8.8.8.8".parse().unwrap(),
            "127.0.0.1".parse().unwrap(),
        ]);
        assert_eq!(
            parse("https://fcm.googleapis.com/x", &Policy::PUSH, &both)
                .await
                .err()
                .unwrap(),
            Refused::Address
        );
        both.allow_private = true;
        assert!(
            parse("https://fcm.googleapis.com/x", &Policy::PUSH, &both)
                .await
                .is_ok()
        );
    }

    // R3.40 38: one lookup, even if a second would answer privately.
    #[tokio::test]
    async fn one_lookup_happens() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let transport = Transport {
            resolver: Some(Arc::new(move |_| {
                if counted.fetch_add(1, Ordering::Relaxed) == 0 {
                    vec!["8.8.8.8".parse().unwrap()]
                } else {
                    vec!["127.0.0.1".parse().unwrap()]
                }
            })),
            ..Transport::default()
        };
        assert!(
            parse("https://fcm.googleapis.com/x", &Policy::PUSH, &transport)
                .await
                .is_ok()
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    // R3.40 37: a refused address opens no connection at all.
    #[tokio::test]
    async fn a_refused_address_opens_no_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let transport = Transport {
            resolver: Some(Arc::new(|_| vec!["127.0.0.1".parse().unwrap()])),
            allow_private: false,
            port: Some(port),
            ..Transport::default()
        };
        let refused = parse("https://fcm.googleapis.com/x", &Policy::PUSH, &transport)
            .await
            .err()
            .unwrap();
        assert_eq!(refused, Refused::Address);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "the guard connected to a refused address"
        );
    }

    #[test]
    fn every_status_is_classified_once() {
        assert_eq!(classify(201, None), Verdict::Accepted);
        assert_eq!(classify(204, None), Verdict::Accepted);
        assert_eq!(classify(404, None), Verdict::Gone);
        assert_eq!(classify(410, None), Verdict::Gone);
        assert_eq!(
            classify(429, Some(Duration::from_secs(90))),
            Verdict::Slow(Duration::from_secs(90))
        );
        assert_eq!(
            classify(429, Some(Duration::from_hours(9))),
            Verdict::Slow(SLOW_MAX)
        );
        // Review: a zero `Retry-After` never means retry now.
        assert!(
            matches!(classify(429, Some(Duration::ZERO)), Verdict::Slow(wait) if wait >= SLOW_MIN),
            "a zero Retry-After waits at least {SLOW_MIN:?}"
        );
        for status in [301, 302, 400, 403, 405, 413, 500, 503] {
            assert_eq!(classify(status, None), Verdict::Failing, "{status}");
        }
    }
    // Test 3.
    #[tokio::test]
    async fn webhook_urls_parse() {
        let public = transport(vec!["8.8.8.8".parse().unwrap()]);
        let target = parse(
            "https://runner.example.com/x",
            &Policy::webhook(false),
            &public,
        )
        .await
        .unwrap();
        assert_eq!(target.host, "runner.example.com");
        assert_eq!(target.host_header, "runner.example.com");
        assert_eq!(target.origin, "https://runner.example.com");
        assert_eq!(target.path, "/x");
        assert!(target.tls);

        // An `@` in the path or query is not userinfo.
        let target = parse(
            "https://runner.example.com/hook?to=ops@example.com",
            &Policy::webhook(false),
            &public,
        )
        .await
        .unwrap();
        assert_eq!(target.host, "runner.example.com");
        assert_eq!(target.path, "/hook?to=ops@example.com");
        assert_eq!(target.addrs, [SocketAddr::from(([8, 8, 8, 8], 443))]);

        let target = parse(
            "https://runner.example.com:8443/x?a=b",
            &Policy::webhook(false),
            &public,
        )
        .await
        .unwrap();
        assert_eq!(target.host_header, "runner.example.com:8443");
        assert_eq!(target.origin, "https://runner.example.com:8443");
        assert_eq!(target.path, "/x?a=b");
        assert_eq!(target.addrs, [SocketAddr::from(([8, 8, 8, 8], 8443))]);
        assert!(target.tls);

        let none = Transport::default();
        let target = parse("http://127.0.0.1:8787/reef", &Policy::webhook(false), &none)
            .await
            .unwrap();
        assert!(!target.tls);
        assert_eq!(target.host, "127.0.0.1");
        assert_eq!(target.host_header, "127.0.0.1:8787");
        assert_eq!(target.origin, "http://127.0.0.1:8787");
        assert_eq!(target.path, "/reef");
        assert_eq!(target.addrs, [SocketAddr::from(([127, 0, 0, 1], 8787))]);

        let target = parse("http://localhost:9/x", &Policy::webhook(false), &none)
            .await
            .unwrap();
        assert_eq!(target.host, "localhost");
        assert_eq!(target.host_header, "localhost:9");
        assert_eq!(
            target.addrs,
            [
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9),
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 9),
            ]
        );
        assert!(!target.tls);

        let target = parse("http://[::1]:7/x", &Policy::webhook(false), &none)
            .await
            .unwrap();
        assert_eq!(target.host, "::1");
        assert_eq!(target.host_header, "[::1]:7");
        assert_eq!(target.origin, "http://[::1]:7");
        assert_eq!(
            target.addrs,
            [SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 7)]
        );
        assert!(!target.tls);

        let target = parse("https://10.0.0.5/x", &Policy::webhook(true), &none)
            .await
            .unwrap();
        assert!(target.tls);
        assert_eq!(target.host, "10.0.0.5");
        assert_eq!(target.host_header, "10.0.0.5");
        assert_eq!(target.addrs, [SocketAddr::from(([10, 0, 0, 5], 443))]);
    }

    // Test 4.
    #[tokio::test]
    async fn webhook_refused_urls() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let counted_transport = Transport {
            resolver: Some(Arc::new(move |_| {
                counted.fetch_add(1, Ordering::Relaxed);
                vec!["8.8.8.8".parse().unwrap()]
            })),
            ..Transport::default()
        };
        let long = format!("https://runner.example.com/{}", "a".repeat(MAX_URL));
        let cases = [
            ("http://runner.example.com/x", Refused::Scheme),
            ("http://10.0.0.5/x", Refused::Scheme),
            ("http://[::ffff:127.0.0.1]/x", Refused::Scheme),
            ("https://runner.example.com:0/x", Refused::Port),
            ("https://user@runner.example.com/x", Refused::User),
            ("https://runner.example.com/x#f", Refused::Fragment),
            (long.as_str(), Refused::Length),
            ("https://Runner.example.com/x", Refused::Host),
            ("https://runner.example.com./x", Refused::Host),
        ];
        for (url, expected) in cases {
            assert_eq!(
                parse(url, &Policy::webhook(false), &counted_transport)
                    .await
                    .err()
                    .unwrap(),
                expected,
                "parse {url}"
            );
            assert_eq!(check_webhook_url(url).unwrap_err(), expected, "check {url}");
        }
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "a refused URL makes no lookup"
        );
    }

    // Test 5.
    #[tokio::test]
    async fn webhook_addresses_are_admitted_by_class() {
        let url = "https://runner.example.com/x";
        for allow_private in [false, true] {
            let public = transport(vec!["8.8.8.8".parse().unwrap()]);
            assert!(
                parse(url, &Policy::webhook(allow_private), &public)
                    .await
                    .is_ok()
            );
        }
        let private = transport(vec!["10.0.0.5".parse().unwrap()]);
        assert_eq!(
            parse(url, &Policy::webhook(false), &private)
                .await
                .err()
                .unwrap(),
            Refused::Private
        );
        assert!(parse(url, &Policy::webhook(true), &private).await.is_ok());
        for allow_private in [false, true] {
            let loopback = transport(vec!["127.0.0.1".parse().unwrap()]);
            assert_eq!(
                parse(url, &Policy::webhook(allow_private), &loopback)
                    .await
                    .err()
                    .unwrap(),
                Refused::Address
            );
        }
        for answer in ["169.254.169.254", "100.100.100.200", "fd00:ec2::254"] {
            let never = transport(vec![answer.parse().unwrap()]);
            assert_eq!(
                parse(url, &Policy::webhook(true), &never)
                    .await
                    .err()
                    .unwrap(),
                Refused::Address,
                "{answer}"
            );
        }
        let mixed = transport(vec![
            "8.8.8.8".parse().unwrap(),
            "10.0.0.5".parse().unwrap(),
        ]);
        assert_eq!(
            parse(url, &Policy::webhook(false), &mixed)
                .await
                .err()
                .unwrap(),
            Refused::Private
        );
    }

    // Test 6.
    #[tokio::test]
    async fn localhost_is_never_resolved() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let counted_transport = Transport {
            resolver: Some(Arc::new(move |_| {
                counted.fetch_add(1, Ordering::Relaxed);
                vec!["8.8.8.8".parse().unwrap()]
            })),
            ..Transport::default()
        };
        parse(
            "http://localhost:1/x",
            &Policy::webhook(false),
            &counted_transport,
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        parse(
            "http://127.0.0.1:1/x",
            &Policy::webhook(false),
            &counted_transport,
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        parse(
            "https://runner.example.com/x",
            &Policy::webhook(false),
            &counted_transport,
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    // Test 7.
    #[tokio::test]
    async fn push_refuses_what_webhooks_allow() {
        let public = transport(vec!["8.8.8.8".parse().unwrap()]);
        assert_eq!(
            parse("http://127.0.0.1/x", &Policy::PUSH, &public)
                .await
                .err()
                .unwrap(),
            Refused::Scheme
        );
        assert_eq!(
            parse("https://1.2.3.4/x", &Policy::PUSH, &public)
                .await
                .err()
                .unwrap(),
            Refused::Host
        );
        assert_eq!(
            parse("https://fcm.googleapis.com:8443/x", &Policy::PUSH, &public)
                .await
                .err()
                .unwrap(),
            Refused::Port
        );
        let none = Transport::default();
        assert!(
            parse("http://127.0.0.1/x", &Policy::webhook(false), &none)
                .await
                .is_ok()
        );
        let public = transport(vec!["1.2.3.4".parse().unwrap()]);
        assert!(
            parse(
                "https://runner.example.com/x",
                &Policy::webhook(false),
                &public
            )
            .await
            .is_ok()
        );
        assert!(
            parse(
                "https://runner.example.com:8443/x",
                &Policy::webhook(false),
                &public
            )
            .await
            .is_ok()
        );
    }

    // Test 8.
    #[tokio::test]
    async fn plain_http_reaches_a_loopback_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut buffer = [0_u8; 1024];
            loop {
                let read = stream.read(&mut buffer).await.unwrap();
                if read == 0 {
                    break;
                }
                head.extend_from_slice(&buffer[..read]);
                if head.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                .await
                .unwrap();
            stream.flush().await.unwrap();
            head
        });
        let url = format!("http://127.0.0.1:{port}/x");
        let transport = Transport::default();
        let target = parse(&url, &Policy::webhook(false), &transport)
            .await
            .unwrap();
        let answer = post(&target, &[], b"hello", &transport, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(answer.status, 204);
        let request = server.await.unwrap();
        assert_eq!(request.first(), Some(&b'P'), "no TLS hello");
        let text = String::from_utf8(request).unwrap();
        assert!(text.starts_with("POST /x HTTP/1.1\r\n"), "{text}");
        assert!(
            text.contains(&format!("Host: 127.0.0.1:{port}\r\n")),
            "{text}"
        );
    }
}
