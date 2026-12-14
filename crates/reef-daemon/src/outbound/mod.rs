//! The one way out of the daemon (R3.40, ADR 0119), shared with R3.46: a
//! URL is parsed against a host allowlist, its name is resolved once, every
//! answer is checked for a public unicast address, and the connection tries
//! the checked addresses in order until one connects. No proxy variable is
//! read, no redirect is followed, and nothing of the answer's body or
//! headers is returned.
//!
//! Push is the first caller: the four push services, port 443, never a
//! private address. R3.46 widens [`Hosts`] and its own policy may allow
//! loopback and private addresses.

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
}

/// A checked destination: the addresses the connection may go to, and the
/// name the certificate is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    /// Every checked address, one per answer, in the resolver's order and
    /// all on the same port: 443 but in a test. The first that connects is
    /// the exchange, so an unreachable first family is no failure.
    pub addrs: Vec<SocketAddr>,
    /// The DNS name, as the URL gave it.
    pub host: String,
    /// `https://<host>`: the VAPID JWT's `aud`.
    pub origin: String,
    /// The path and query.
    pub path: String,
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
    /// A name with no answer, or an answer that is not public unicast.
    Address,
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
        if policy.allow_private {
            return true;
        }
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

/// A URL split into its authority and path, before the allowlist.
struct Parts {
    host: String,
    path: String,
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
    let rest = url.strip_prefix("https://").ok_or(Refused::Scheme)?;
    if rest.contains('#') {
        return Err(Refused::Fragment);
    }
    if rest.contains('@') {
        return Err(Refused::User);
    }
    let (authority, path) = match rest.find(['/', '?']) {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(Refused::Host);
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if let Some(port) = port
        && port.parse::<u16>().ok() != Some(443)
    {
        return Err(Refused::Port);
    }
    if host.is_empty()
        || host.parse::<IpAddr>().is_ok()
        || host.starts_with('[')
        || host.ends_with('.')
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
    let path = if path.starts_with('?') {
        format!("/{path}")
    } else {
        path.to_owned()
    };
    Ok(Parts {
        host: host.to_owned(),
        path,
    })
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
    }
}

fn under(host: &str, base: &str) -> bool {
    host.strip_suffix(base)
        .is_some_and(|label| label.is_empty() || label.ends_with('.'))
        && host.len() > base.len()
}

/// Parses and checks `url` at subscription and again at send: the host
/// allowlist, one DNS lookup, and public unicast addresses only.
pub(crate) async fn parse(
    url: &str,
    policy: &Policy,
    transport: &Transport,
) -> Result<Target, Refused> {
    let parts = split(url)?;
    if !allowed(&parts.host, policy.hosts) {
        return Err(Refused::Host);
    }
    let answers = transport.resolve(&parts.host).await?;
    if !address::all_public(&answers) && !transport.private_allowed(*policy) {
        return Err(Refused::Address);
    }
    if answers.is_empty() {
        return Err(Refused::Address);
    }
    #[cfg(any(test, feature = "testing"))]
    let port = transport.port.unwrap_or(443);
    #[cfg(not(any(test, feature = "testing")))]
    let port = 443;
    Ok(Target {
        addrs: answers
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect(),
        origin: format!("https://{}", parts.host),
        host: parts.host,
        path: parts.path,
    })
}

/// How many bytes of an answer are read and dropped.
pub(crate) const MAX_RESPONSE: usize = 4 << 10;
/// One message's whole exchange.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(10);

/// Posts `body` to `target`, with `headers`, and reads at most
/// [`MAX_RESPONSE`] bytes within [`TIMEOUT`].
pub(crate) async fn post(
    target: &Target,
    headers: &[(String, String)],
    body: &[u8],
    transport: &Transport,
) -> Result<reef_client::http::Answer, SendError> {
    let config = transport.tls()?;
    reef_client::http::send(
        &target.addrs,
        Some(&target.host),
        Some(config),
        &reef_client::http::Request {
            method: "POST",
            host_header: &target.host,
            path: &target.path,
            headers,
            body: Some(body),
            max_response: MAX_RESPONSE,
        },
        TIMEOUT,
    )
    .await
    .map_err(|error| SendError::new(error.problem))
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
    use std::sync::atomic::{AtomicUsize, Ordering};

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
}
