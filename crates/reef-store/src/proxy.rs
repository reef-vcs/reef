//! The PROXY protocol v2 header a load balancer puts before a client's bytes
//! (ADR 0129 decision 13). Version 1 is refused.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use tokio::io::{AsyncRead, AsyncReadExt as _};

const SIGNATURE: [u8; 12] = *b"\r\n\r\n\0\r\nQUIT\n";
/// The longest the addresses and extensions after the fixed part may be. A
/// balancer that adds a client certificate's extensions stays well under it.
const MAX_REST: usize = 4096;

/// Why a connection from a trusted proxy was refused.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ProxyError {
    /// The first bytes are no version 2 signature: version 1, TLS, or noise.
    #[error("it does not begin with a PROXY protocol v2 header")]
    NotV2,
    /// The signature is there and what follows it cannot be used.
    #[error("its PROXY protocol header {0}")]
    Malformed(&'static str),
    #[error("it ended or failed inside the PROXY protocol header: {0}")]
    Io(#[from] io::Error),
}

/// Reads one header, and no byte after it. `None` is a header that names no
/// client, as a balancer's own health check sends: the client is then the
/// peer.
pub(crate) async fn read(
    stream: &mut (impl AsyncRead + Unpin),
) -> Result<Option<IpAddr>, ProxyError> {
    let mut signature = [0_u8; 12];
    stream.read_exact(&mut signature).await?;
    if signature != SIGNATURE {
        return Err(ProxyError::NotV2);
    }
    let [version_command, family, high, low] = {
        let mut fixed = [0_u8; 4];
        stream.read_exact(&mut fixed).await?;
        fixed
    };
    if version_command >> 4 != 2 {
        return Err(ProxyError::NotV2);
    }
    let length = usize::from(u16::from_be_bytes([high, low]));
    if length > MAX_REST {
        return Err(ProxyError::Malformed("is longer than 4096 bytes"));
    }
    let mut rest = vec![0_u8; length];
    stream.read_exact(&mut rest).await?;
    match (version_command & 0x0f, family) {
        // LOCAL, and PROXY with no address.
        (0, _) | (1, 0x00) => Ok(None),
        // TCP over IPv4: source, destination, two ports.
        (1, 0x11) if length >= 12 => {
            let source: [u8; 4] = std::array::from_fn(|at| rest[at]);
            Ok(Some(IpAddr::V4(Ipv4Addr::from(source))))
        }
        // TCP over IPv6.
        (1, 0x21) if length >= 36 => {
            let source: [u8; 16] = std::array::from_fn(|at| rest[at]);
            Ok(Some(IpAddr::V6(Ipv6Addr::from(source))))
        }
        (1, 0x11 | 0x21) => Err(ProxyError::Malformed("is too short for its addresses")),
        (1, _) => Err(ProxyError::Malformed("names a family that is not TCP")),
        _ => Err(ProxyError::Malformed("has an unknown command")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(version_command: u8, family: u8, rest: &[u8]) -> Vec<u8> {
        let mut bytes = SIGNATURE.to_vec();
        bytes.extend([version_command, family]);
        bytes.extend(u16::try_from(rest.len()).unwrap().to_be_bytes());
        bytes.extend(rest);
        bytes
    }

    async fn parse(bytes: &[u8]) -> Result<(Option<IpAddr>, usize), ProxyError> {
        let mut left = bytes;
        let client = read(&mut left).await?;
        Ok((client, left.len()))
    }

    #[tokio::test]
    async fn parses_v2_and_refuses_garbage() {
        let mut four = vec![203, 0, 113, 7, 10, 0, 0, 1, 0xc0, 0, 0x1d, 0x2e];
        let mut six = Vec::new();
        for address in ["2001:db8::7", "2001:db8::1"] {
            six.extend(address.parse::<Ipv6Addr>().unwrap().octets());
        }
        six.extend([0xc0, 0, 0x1d, 0x2e]);
        // An extension after the addresses is skipped, and what follows the
        // header is left unread.
        four.extend([0x04, 0, 1, 0]);
        let mut sent = header(0x21, 0x11, &four);
        sent.extend(b"hello");
        let v4 = Some("203.0.113.7".parse().unwrap());
        assert_eq!(parse(&sent).await.unwrap(), (v4, 5));
        let v6 = Some("2001:db8::7".parse().unwrap());
        assert_eq!(parse(&header(0x21, 0x21, &six)).await.unwrap(), (v6, 0));
        for unnamed in [
            header(0x20, 0x00, &[]),
            header(0x20, 0x11, &four),
            header(0x21, 0x00, &[]),
        ] {
            assert_eq!(parse(&unnamed).await.unwrap(), (None, 0));
        }

        let v1 = b"PROXY TCP4 203.0.113.7 10.0.0.1 49152 7470\r\n";
        for not_v2 in [
            &v1[..],
            b"PROXY UNKNOWN\r\n",
            b"\x16\x03\x01\x02\x00\x01\x00\x01\xfc\x03\x03\x00",
        ] {
            assert!(matches!(parse(not_v2).await, Err(ProxyError::NotV2)));
        }
        assert!(matches!(
            parse(&header(0x31, 0x11, &four)).await,
            Err(ProxyError::NotV2)
        ));
        for bad in [
            header(0x21, 0x11, &four[..11]),
            header(0x21, 0x21, &six[..35]),
            // UDP, a Unix socket, and a command that does not exist.
            header(0x21, 0x12, &four),
            header(0x21, 0x31, &[0; 216]),
            header(0x22, 0x11, &four),
            header(0x21, 0x11, &[0; MAX_REST + 1]),
        ] {
            assert!(matches!(parse(&bad).await, Err(ProxyError::Malformed(_))));
        }
        let whole = header(0x21, 0x11, &four);
        for cut in [0, 5, 12, 15, 20] {
            assert!(matches!(parse(&whole[..cut]).await, Err(ProxyError::Io(_))));
        }
    }
}
