//! The API listener's connections (ADR 0129 decision 13): accepted and
//! handshaken off the accept loop, at most [`MAX_HANDSHAKES`] at once, each
//! within its timeout. A trusted proxy's header is read before the handshake,
//! and names the client.
//!
//! It serves a loopback address only, until it has PROXY protocol, backoff
//! and a limit on connections that show no token.

use std::future::Future as _;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use nix::errno::Errno;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream, lookup_host};
use tokio::sync::{Semaphore, mpsc};
use tokio::time::{Instant, sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use tonic::transport::server::Connected;

use crate::proxy;
use crate::store::StartError;

/// How many handshakes may be under way at once; accepting waits for a slot,
/// and the kernel's backlog holds who waits.
pub(crate) const MAX_HANDSHAKES: usize = 256;
/// How long a handshake may take.
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a trusted proxy's header may take.
pub(crate) const PROXY_HEADER_TIMEOUT: Duration = Duration::from_secs(5);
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

/// A connection that finished its handshake, ended when the server's time to
/// stop is up.
pub(crate) struct Conn {
    stream: TlsStream<TcpStream>,
    ended: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl Connected for Conn {
    type ConnectInfo = ();

    fn connect_info(&self) {}
}

impl Conn {
    /// Whether the server ended the connection; registers the waker otherwise.
    fn ended(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        if self.ended.as_mut().poll(cx).is_ready() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "the server is stopping",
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
            accepted = async {
                let slot = Arc::clone(&intake.handshakes).acquire_owned().await;
                (slot, listener.accept().await)
            } => accepted,
        };
        let (slot, stream, peer) = match accepted {
            (Ok(slot), Ok((stream, peer))) => (slot, stream, peer.ip()),
            // The semaphore is never closed.
            (Err(_), _) => return,
            (Ok(_), Err(error)) => {
                if warned_at.is_none_or(|at| at.elapsed() >= WARN_EVERY) {
                    tracing::warn!(error = %error, "accepting a connection failed; backing off");
                    warned_at = Some(Instant::now());
                }
                sleep(ACCEPT_BACKOFF).await;
                continue;
            }
        };
        // Frames are small and answered at once.
        let _ = stream.set_nodelay(true);
        let acceptor = intake.acceptor.clone();
        let connections = intake.connections.clone();
        let ended = intake.cut.clone().cancelled_owned();
        let within = intake.handshake_timeout;
        let proxied = intake.trusted_proxies.contains(&peer.to_canonical());
        let header_within = intake.proxy_header_timeout;
        tokio::spawn(async move {
            let mut stream = stream;
            if proxied {
                let client = match timeout(header_within, proxy::read(&mut stream)).await {
                    Ok(Ok(client)) => client.unwrap_or(peer),
                    Ok(Err(error)) => {
                        tracing::debug!(error = %error, "a trusted proxy's connection was refused");
                        return;
                    }
                    Err(_) => {
                        tracing::debug!("a trusted proxy's header did not arrive in time");
                        return;
                    }
                };
                tracing::debug!(address = %client, "a proxy's connection");
            }
            let handshake = timeout(within, acceptor.accept(stream)).await;
            drop(slot);
            match handshake {
                Ok(Ok(stream)) => {
                    let ended = Box::pin(ended);
                    let _ = connections.send(Ok(Conn { stream, ended })).await;
                }
                Ok(Err(error)) => tracing::debug!(error = %error, "a TLS handshake failed"),
                Err(_) => tracing::debug!("a TLS handshake timed out"),
            }
        });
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
