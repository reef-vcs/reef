//! The API listener's connections (ADR 0129 decision 13). Each is counted as
//! it is accepted, then, off the accept loop, a trusted proxy's header is
//! read, the client's address is admitted and the handshake is made, at most
//! [`MAX_HANDSHAKES`] at once. Accepting never waits, so a connection over a
//! bound is closed at once rather than left in the kernel's backlog.

use std::future::Future as _;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use nix::errno::Errno;
use nix::sys::resource::{Resource, getrlimit, setrlimit};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream, lookup_host};
use tokio::sync::{Semaphore, mpsc};
use tokio::time::{Instant, sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use tonic::transport::server::Connected;

use crate::config::ListenConfig;
use crate::limits::{Admission, Caps, Peer, Slot};
use crate::metrics::Metrics;
use crate::proxy;
use crate::store::StartError;

/// How many handshakes may be under way at once.
pub(crate) const MAX_HANDSHAKES: usize = 256;
/// Of those, how many one address may have under way or waiting.
const HANDSHAKES_PER_ADDRESS: usize = MAX_HANDSHAKES / 4;
/// How long a handshake may take, its wait for a slot included.
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a trusted proxy's header may take.
pub(crate) const PROXY_HEADER_TIMEOUT: Duration = Duration::from_secs(5);
/// Descriptors kept back from connections: for the bucket's 64 requests, the
/// ops port's 64 connections, the replica's own database sessions, the
/// listeners and the files it reads. Beside them go the database pool's.
const OTHER_DESCRIPTORS: u64 = 256;
/// The fewest connections a server is started with.
const FEWEST_CONNECTIONS: u64 = 16;
/// How long accepting waits after it failed, as with no file descriptor left.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
/// Between two warnings that accepting fails.
const WARN_EVERY: Duration = Duration::from_secs(10);
/// How long looking the listener's host name up may take.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);

/// The addresses `address` names, every one of them this machine's own.
/// `resolved` stands in for the lookup.
pub(crate) async fn loopback(
    address: &str,
    resolved: Option<Vec<SocketAddr>>,
) -> Result<Vec<SocketAddr>, StartError> {
    let unresolved = |why: String| StartError::Listen(format!("cannot look up {address}: {why}"));
    let addresses: Vec<SocketAddr> = match resolved {
        Some(addresses) => addresses,
        None => timeout(RESOLVE_TIMEOUT, lookup_host(address))
            .await
            .map_err(|_| unresolved("no answer in time".to_owned()))?
            .map_err(|error| unresolved(error.to_string()))?
            .collect(),
    };
    if addresses.is_empty() {
        return Err(unresolved("it names no address".to_owned()));
    }
    if let Some(open) = addresses
        .iter()
        .find(|address| !address.ip().to_canonical().is_loopback())
    {
        return Err(StartError::Listen(format!(
            "{address} is {} which is not a loopback address. This build serves only its own \
             machine: it does not yet read PROXY protocol, back off an address that guesses \
             tokens or close a connection that shows none. Set listen.address to 127.0.0.1:7470 \
             or [::1]:7470",
            open.ip()
        )));
    }
    Ok(addresses)
}

/// The connection limits that `open_files` descriptors leave room for. A
/// replica that ran out could not open the connections it reads the tokens
/// and the bucket over, so it takes fewer clients instead.
fn fit(open_files: u64, listen: &ListenConfig, database_connections: usize) -> Option<Caps> {
    let kept = OTHER_DESCRIPTORS.saturating_add(database_connections as u64);
    let room = open_files.saturating_sub(kept);
    if room < FEWEST_CONNECTIONS.min(listen.max_connections as u64) {
        return None;
    }
    let room = usize::try_from(room).unwrap_or(usize::MAX);
    let mut per_address = listen.max_connections_per_address;
    // Fewer than asked for: no address may then hold more than a quarter.
    if room < listen.max_connections {
        per_address = per_address.min((room / 4).max(1));
    }
    Some(Caps {
        connections: listen.max_connections.min(room),
        per_address,
        handshaking_per_address: HANDSHAKES_PER_ADDRESS,
    })
}

/// Raises the process's limit on open files as far as the connections need and
/// it may, and answers the limits that leaves room for.
pub(crate) fn caps(listen: &ListenConfig, database_connections: usize) -> Result<Caps, StartError> {
    let limit = |error: Errno| StartError::Listen(format!("the limit on open files: {error}"));
    let (mut soft, hard) = getrlimit(Resource::RLIMIT_NOFILE).map_err(limit)?;
    let wanted = (listen.max_connections as u64)
        .saturating_add(OTHER_DESCRIPTORS)
        .saturating_add(database_connections as u64)
        .min(hard);
    // macOS refuses a soft limit above `OPEN_MAX`, so that is the second try.
    for most in [wanted, wanted.min(10_240)] {
        if soft < most && setrlimit(Resource::RLIMIT_NOFILE, most, hard).is_ok() {
            soft = most;
        }
    }
    let caps = fit(soft, listen, database_connections).ok_or_else(|| {
        StartError::Listen(format!(
            "the limit on open files is {soft}, too few to serve: raise it, as with `ulimit -n`"
        ))
    })?;
    if caps.connections < listen.max_connections {
        tracing::warn!(
            connections_count = caps.connections,
            per_address_count = caps.per_address,
            open_files_count = soft,
            "the limit on open files leaves room for fewer connections than listen.max_connections"
        );
    }
    Ok(caps)
}

/// Whether `error` says this machine has no such address, as for `::1` where
/// IPv6 is off.
fn not_here(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::AddrNotAvailable
        || error
            .raw_os_error()
            .is_some_and(|code| Errno::from_raw(code) == Errno::EAFNOSUPPORT)
}

/// Listens on every one of `addresses`, so that no other process can take the
/// name's other address. A port of 0 is chosen once, for the first. An address
/// this machine does not have is left out, with a warning, where another is
/// bound.
pub(crate) async fn bind(
    addresses: &[SocketAddr],
) -> Result<Vec<TcpListener>, (SocketAddr, io::Error)> {
    bind_each(addresses, async |address| {
        let listener = TcpListener::bind(address).await?;
        let bound = listener.local_addr()?;
        Ok((listener, bound))
    })
    .await
}

/// [`bind`] over `listen`, which answers a listener and where it is. The error
/// names the address it is about.
async fn bind_each<L>(
    addresses: &[SocketAddr],
    listen: impl AsyncFn(SocketAddr) -> io::Result<(L, SocketAddr)>,
) -> Result<Vec<L>, (SocketAddr, io::Error)> {
    let mut listeners = Vec::new();
    let mut bound: Vec<SocketAddr> = Vec::new();
    let mut lacking = Vec::new();
    for &named in addresses {
        let mut address = named;
        if address.port() == 0
            && let Some(first) = bound.first()
        {
            address.set_port(first.port());
        }
        // A lookup may name one address twice.
        if bound.contains(&address) {
            continue;
        }
        match listen(address).await {
            Ok((listener, at)) => {
                bound.push(at);
                listeners.push(listener);
            }
            Err(error) if not_here(&error) => lacking.push((address, error)),
            Err(error) => return Err((address, error)),
        }
    }
    if listeners.is_empty()
        && let Some(refused) = lacking.pop()
    {
        return Err(refused);
    }
    for (address, error) in lacking {
        tracing::warn!(
            address = %address,
            error = %error,
            "this machine has no such address, so it is not listened on"
        );
    }
    Ok(listeners)
}

/// A connection that finished its handshake, counted until it drops, and
/// ended when the server's time to stop is up or it shows no live token.
pub(crate) struct Conn {
    stream: TlsStream<TcpStream>,
    ended: Pin<Box<WaitForCancellationFutureOwned>>,
    slot: Slot,
}

impl Connected for Conn {
    type ConnectInfo = Peer;

    fn connect_info(&self) -> Peer {
        self.slot.peer()
    }
}

impl Conn {
    /// Whether the server ended the connection; registers the waker otherwise.
    fn ended(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        if self.ended.as_mut().poll(cx).is_ready() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "the server ended the connection",
            ));
        }
        Ok(())
    }
}

impl AsyncRead for Conn {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.ended(cx)?;
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Conn {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.ended(cx)?;
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.ended(cx)?;
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.ended(cx)?;
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}

/// What an accept loop hands the server, and how it is told to stop.
#[derive(Clone)]
pub(crate) struct Intake {
    /// The server's [`MAX_HANDSHAKES`] slots, which its listeners share.
    pub(crate) handshakes: Arc<Semaphore>,
    pub(crate) acceptor: TlsAcceptor,
    pub(crate) handshake_timeout: Duration,
    pub(crate) proxy_header_timeout: Duration,
    /// The peers that send a PROXY protocol header, canonical.
    pub(crate) trusted_proxies: Arc<[IpAddr]>,
    pub(crate) admission: Arc<Admission>,
    pub(crate) metrics: Arc<Metrics>,
    /// Cancelled to stop accepting.
    pub(crate) closing: CancellationToken,
    /// Cancelled to end the connections that remain.
    pub(crate) cut: CancellationToken,
    pub(crate) connections: mpsc::Sender<io::Result<Conn>>,
}

/// Accepts from `listener` until `closing`.
pub(crate) async fn accept(listener: TcpListener, intake: Intake) {
    let mut warned_at: Option<Instant> = None;
    loop {
        let accepted = tokio::select! {
            () = intake.closing.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(error) => {
                if warned_at.is_none_or(|at| at.elapsed() >= WARN_EVERY) {
                    tracing::warn!(error = %error, "accepting a connection failed; backing off");
                    warned_at = Some(Instant::now());
                }
                sleep(ACCEPT_BACKOFF).await;
                continue;
            }
        };
        let end = intake.cut.child_token();
        let Some(slot) = intake.admission.open(end.clone()) else {
            intake.metrics.refused("connections", Some(peer.ip()));
            continue;
        };
        // A proxy's client is known only once its header is read.
        let proxied = intake.trusted_proxies.contains(&peer.ip().to_canonical());
        if !proxied && let Err(refusal) = slot.admit(peer.ip()) {
            intake.metrics.refused(refusal.limit(), Some(peer.ip()));
            continue;
        }
        // Frames are small and answered at once.
        let _ = stream.set_nodelay(true);
        let intake = intake.clone();
        tokio::spawn(async move {
            let mut stream = stream;
            if proxied {
                let header = timeout(intake.proxy_header_timeout, proxy::read(&mut stream)).await;
                let client = match header {
                    Ok(Ok(client)) => client.unwrap_or_else(|| peer.ip()),
                    Ok(Err(error)) => {
                        intake.metrics.proxy_refusals.inc();
                        tracing::debug!(error = %error, "a trusted proxy's connection was refused");
                        return;
                    }
                    Err(_) => {
                        intake.metrics.proxy_refusals.inc();
                        tracing::debug!("a trusted proxy's header did not arrive in time");
                        return;
                    }
                };
                if let Err(refusal) = slot.admit(client) {
                    intake.metrics.refused(refusal.limit(), Some(client));
                    return;
                }
            }
            connect(stream, slot, end, intake).await;
        });
    }
}

/// Makes the handshake and hands the connection to the server.
async fn connect(stream: TcpStream, slot: Slot, end: CancellationToken, intake: Intake) {
    let handshake = timeout(intake.handshake_timeout, async {
        // The semaphore is never closed.
        let _held = intake.handshakes.acquire().await.ok()?;
        Some(intake.acceptor.accept(stream).await)
    })
    .await;
    match handshake {
        Ok(Some(Ok(stream))) => {
            slot.handshaken();
            let ended = Box::pin(end.cancelled_owned());
            let conn = Conn {
                stream,
                ended,
                slot,
            };
            let _ = intake.connections.send(Ok(conn)).await;
        }
        Ok(Some(Err(error))) => {
            intake.metrics.handshake_failures.inc();
            tracing::debug!(error = %error, "a TLS handshake failed");
        }
        Ok(None) => {}
        Err(_) => {
            intake.metrics.handshake_failures.inc();
            tracing::debug!("a TLS handshake timed out");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine that lacks `absent` and has `taken` in use.
    async fn listen(
        addresses: &[SocketAddr],
        absent: &[SocketAddr],
        taken: &[SocketAddr],
        lacking: fn() -> io::Error,
    ) -> Result<Vec<SocketAddr>, (SocketAddr, io::Error)> {
        bind_each(addresses, async |address| {
            if absent.contains(&address) {
                Err(lacking())
            } else if taken.contains(&address) {
                Err(io::ErrorKind::AddrInUse.into())
            } else {
                Ok((address, address))
            }
        })
        .await
    }

    /// Each connection needs a descriptor, and so do the sessions the tokens
    /// are read over, which a full table must not take.
    #[test]
    fn connections_leave_descriptors_for_the_server() {
        let listen = ListenConfig::default();
        let kept = OTHER_DESCRIPTORS + 32;
        let of = |open_files| fit(open_files, &listen, 32).map(|c| (c.connections, c.per_address));
        assert_eq!(of(u64::MAX), Some((4096, 256)));
        assert_eq!(of(4096 + kept), Some((4096, 256)));
        // Common as a default: no address may hold it all.
        assert_eq!(of(1024), Some((1024 - 288, 184)));
        assert_eq!(of(kept + 16), Some((16, 4)));
        assert_eq!(of(kept + 15), None);
        assert_eq!(of(256), None);
    }

    /// A name's address that this machine does not have, as `::1` where IPv6
    /// is off, is left out. One in use is another process listening under the
    /// name, and refuses the start.
    #[tokio::test]
    async fn an_address_the_machine_lacks_is_skipped_and_one_in_use_is_not() {
        let six: SocketAddr = "[::1]:7470".parse().unwrap();
        let four: SocketAddr = "127.0.0.1:7470".parse().unwrap();
        let both = [six, four];
        let unavailable = || io::Error::from(io::ErrorKind::AddrNotAvailable);
        let no_family = || io::Error::from_raw_os_error(Errno::EAFNOSUPPORT as i32);

        for lacking in [unavailable as fn() -> io::Error, no_family] {
            let listening = listen(&both, &[six], &[], lacking).await.unwrap();
            assert_eq!(listening, [four]);
        }

        let (about, error) = listen(&both, &both, &[], unavailable).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrNotAvailable);
        assert!(both.contains(&about), "{about}");

        let (about, error) = listen(&both, &[six], &[four], unavailable)
            .await
            .unwrap_err();
        assert_eq!((about, error.kind()), (four, io::ErrorKind::AddrInUse));
    }
}
