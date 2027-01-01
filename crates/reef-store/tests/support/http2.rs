//! HTTP/2 written by hand, to send what a gRPC client never would: more
//! requests than the server reads, and every request before any answer.

use std::net::SocketAddr;
use std::time::Duration;

use reef_client::remote::{RemoteUrl, tls_connect};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, ReadHalf, WriteHalf, split};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::client::TlsStream;

const DATA: u8 = 0;
const HEADERS: u8 = 1;
const SETTINGS: u8 = 4;
const END_STREAM: u8 = 0x1;
const END_HEADERS: u8 = 0x4;

fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes()[1..]);
    out.push(kind);
    out.push(flags);
    out.extend_from_slice(&stream.to_be_bytes());
    out.extend_from_slice(payload);
}

/// HPACK's integer in the low `bits` bits, after `high`.
fn integer(mut value: usize, bits: u8, high: u8, out: &mut Vec<u8>) {
    let most = (1_usize << bits) - 1;
    if value < most {
        out.push(high | u8::try_from(value).unwrap());
        return;
    }
    out.push(high | u8::try_from(most).unwrap());
    value -= most;
    while value >= 128 {
        out.push(0x80 | u8::try_from(value % 128).unwrap());
        value /= 128;
    }
    out.push(u8::try_from(value).unwrap());
}

/// A header whose name is the `index`th of HPACK's static table, left out of
/// its dynamic one.
fn header(index: usize, value: &[u8], out: &mut Vec<u8>) {
    integer(index, 4, 0, out);
    integer(value.len(), 7, 0, out);
    out.extend_from_slice(value);
}

/// One request: a method, and the token it shows.
pub(crate) struct Request<'a> {
    pub(crate) path: &'a str,
    pub(crate) token: Option<&'a str>,
    /// The bytes of a header that says nothing.
    pub(crate) padding: usize,
}

impl Request<'_> {
    /// This request on `stream`, whole, with the empty message.
    fn write(&self, stream: u32, out: &mut Vec<u8>) {
        // `:method: POST` and `:scheme: https`.
        let mut block = vec![0x83, 0x87];
        header(4, self.path.as_bytes(), &mut block);
        header(1, b"localhost", &mut block);
        header(31, b"application/grpc", &mut block);
        if let Some(token) = self.token {
            header(23, format!("Bearer {token}").as_bytes(), &mut block);
        }
        if self.padding > 0 {
            // `user-agent`.
            header(58, &vec![b'a'; self.padding], &mut block);
        }
        frame(HEADERS, END_HEADERS, stream, &block, out);
        frame(DATA, END_STREAM, stream, &[0; 5], out);
    }
}

/// A connection with its preface sent.
pub(crate) struct Connection {
    read: ReadHalf<TlsStream<TcpStream>>,
    write: WriteHalf<TlsStream<TcpStream>>,
    next: u32,
}

impl Connection {
    pub(crate) async fn open(address: SocketAddr, pin: &str) -> Self {
        let url = RemoteUrl::parse(&format!("https://{address}")).expect("a URL");
        let stream = tls_connect(&url, Some(pin)).await.unwrap();
        let (read, mut write) = split(stream);
        let mut preface = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        frame(SETTINGS, 0, 0, &[], &mut preface);
        write.write_all(&preface).await.unwrap();
        Self {
            read,
            write,
            next: 1,
        }
    }

    /// Sends `count` of `request` in one write, before reading any answer. A
    /// server that reads no further may leave the end of it unsent.
    pub(crate) async fn send(&mut self, request: &Request<'_>, count: usize) {
        let mut out = Vec::new();
        for _ in 0..count {
            request.write(self.next, &mut out);
            self.next += 2;
        }
        let _ = timeout(Duration::from_secs(2), async {
            self.write.write_all(&out).await?;
            self.write.flush().await
        })
        .await;
    }

    /// How many requests are answered before none is for `quiet`.
    pub(crate) async fn answered(&mut self, quiet: Duration) -> usize {
        let mut answered = 0;
        let mut got = Vec::new();
        let mut chunk = [0; 16 * 1024];
        while let Ok(Ok(read @ 1..)) = timeout(quiet, self.read.read(&mut chunk)).await {
            got.extend_from_slice(&chunk[..read]);
            while got.len() >= 9 {
                let length = u32::from_be_bytes([0, got[0], got[1], got[2]]) as usize;
                if got.len() < 9 + length {
                    break;
                }
                let (kind, flags) = (got[3], got[4]);
                if matches!(kind, DATA | HEADERS) && flags & END_STREAM != 0 {
                    answered += 1;
                }
                got.drain(..9 + length);
            }
        }
        answered
    }

    /// Whether the server ends the connection within `within`.
    pub(crate) async fn ends(&mut self, within: Duration) -> bool {
        let mut rest = Vec::new();
        timeout(within, self.read.read_to_end(&mut rest))
            .await
            .is_ok()
    }
}
