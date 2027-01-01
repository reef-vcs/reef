//! A load balancer in front of a served store: it forwards each connection
//! with the bytes a test gives it first, as a PROXY protocol header. TLS stays
//! between the two ends, so a client still pins the store's key.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::AsyncWriteExt as _;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;

pub(crate) struct Balancer {
    pub(crate) address: SocketAddr,
    ended: Arc<AtomicUsize>,
    accept: AbortHandle,
}

impl Drop for Balancer {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl Balancer {
    /// Forwards to `server`, sending `first` before the client's bytes.
    pub(crate) async fn sending(server: SocketAddr, first: Vec<u8>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let ended = Arc::new(AtomicUsize::new(0));
        let count = ended.clone();
        let accept = tokio::spawn(async move {
            loop {
                let (client, _) = listener.accept().await.unwrap();
                let (first, count) = (first.clone(), count.clone());
                tokio::spawn(async move {
                    let mut upstream = TcpStream::connect(server).await?;
                    upstream.write_all(&first).await?;
                    let (mut from_client, mut to_client) = client.into_split();
                    let (mut from_server, mut to_server) = upstream.into_split();
                    // Either end's close ends both.
                    tokio::select! {
                        _ = tokio::io::copy(&mut from_client, &mut to_server) => {}
                        _ = tokio::io::copy(&mut from_server, &mut to_client) => {}
                    }
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, std::io::Error>(())
                });
            }
        });
        Self {
            address,
            ended,
            accept: accept.abort_handle(),
        }
    }

    /// How many of its connections have ended.
    pub(crate) fn ended(&self) -> usize {
        self.ended.load(Ordering::SeqCst)
    }

    /// Forwards to `server` as the balancer of a client at `client`.
    pub(crate) async fn of(server: SocketAddr, client: &str) -> Self {
        Self::sending(server, header(client.parse().unwrap())).await
    }
}

/// A PROXY protocol v2 header naming `client`.
pub(crate) fn header(client: IpAddr) -> Vec<u8> {
    let mut rest = Vec::new();
    let family = match client {
        IpAddr::V4(four) => {
            rest.extend(four.octets());
            rest.extend(Ipv4Addr::LOCALHOST.octets());
            0x11
        }
        IpAddr::V6(six) => {
            rest.extend(six.octets());
            rest.extend(Ipv6Addr::LOCALHOST.octets());
            0x21
        }
    };
    rest.extend([0xc0, 0x00, 0x1d, 0x2e]);
    fixed(0x21, family, &rest)
}

/// The header a balancer sends for its own health check.
pub(crate) fn local() -> Vec<u8> {
    fixed(0x20, 0x00, &[])
}

fn fixed(version_command: u8, family: u8, rest: &[u8]) -> Vec<u8> {
    let mut bytes = b"\r\n\r\n\0\r\nQUIT\n".to_vec();
    bytes.extend([version_command, family]);
    bytes.extend(u16::try_from(rest.len()).unwrap().to_be_bytes());
    bytes.extend(rest);
    bytes
}
