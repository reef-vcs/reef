//! A load balancer in front of a served store: it forwards each connection
//! with the bytes a test gives it first, as a PROXY protocol header. TLS stays
//! between the two ends, so a client still pins the store's key.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use tokio::io::AsyncWriteExt as _;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;

pub(crate) struct Balancer {
    pub(crate) address: SocketAddr,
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
        let accept = tokio::spawn(async move {
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                let first = first.clone();
                tokio::spawn(async move {
                    let mut upstream = TcpStream::connect(server).await?;
                    upstream.write_all(&first).await?;
                    tokio::io::copy_bidirectional(&mut client, &mut upstream).await
                });
            }
        });
        Self {
            address,
            accept: accept.abort_handle(),
        }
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
