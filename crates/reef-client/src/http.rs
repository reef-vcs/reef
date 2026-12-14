//! One HTTP/1.1 exchange over rustls on ring (R3.42, R3.40): the 120 lines
//! keyless signing used, shared with the daemon's outbound guard.
//!
//! The caller parses the URL, resolves the name and builds the TLS
//! configuration; [`send`] connects to the first of the addresses it is
//! given that answers, so a second lookup cannot change where a request
//! goes, and one attempt is one connection. No redirect is followed: a 3xx
//! is the caller's to classify. The answer ends as soon as it is whole: at
//! its head when its status carries no body (1xx, 204, 304), at its body's
//! declared length, at its last chunk, or at the peer's close. A service
//! that answers and keeps the connection open is not waited out. The body
//! is read up to a caller's bound, and `Retry-After` is read when the
//! answer has it.

use std::fmt::Write as _;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use zeroize::Zeroizing;

/// The roots the operating system trusts, for a client configuration.
pub fn os_roots() -> Result<Arc<rustls::ClientConfig>, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    let (added, _) =
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    if added == 0 {
        return Err("no trusted root certificate could be read from the OS".into());
    }
    config_with(provider, roots)
}

/// A client configuration over `roots`: TLS 1.2 or 1.3, ring, and HTTP/1.1
/// as the only protocol.
pub fn config(roots: rustls::RootCertStore) -> Result<Arc<rustls::ClientConfig>, String> {
    config_with(Arc::new(rustls::crypto::ring::default_provider()), roots)
}

fn config_with(
    provider: Arc<rustls::crypto::CryptoProvider>,
    roots: rustls::RootCertStore,
) -> Result<Arc<rustls::ClientConfig>, String> {
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// One request's head and body, in HTTP/1.1.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    /// `GET` or `POST`.
    pub method: &'a str,
    /// The `Host` header's value, with a port when it is not the default.
    pub host_header: &'a str,
    /// The path and query, starting with `/`.
    pub path: &'a str,
    /// Every other header, in order.
    pub headers: &'a [(String, String)],
    /// The body, whose `Content-Length` is written for it.
    pub body: Option<&'a [u8]>,
    /// The answer's body is read to at most this many bytes.
    pub max_response: usize,
}

/// An answer's status, body, and `Retry-After`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    /// The HTTP status.
    pub status: u16,
    /// The body, cut at the request's bound.
    pub body: Vec<u8>,
    /// `Retry-After` in seconds, when the answer names one.
    pub retry_after: Option<Duration>,
}

/// An exchange that failed: no connection, a TLS error, or a malformed
/// answer.
#[derive(Debug, thiserror::Error)]
#[error("{problem}")]
pub struct HttpError {
    /// What went wrong, without a body or a header's value.
    pub problem: String,
}

impl HttpError {
    fn new(problem: impl Into<String>) -> HttpError {
        HttpError {
            problem: problem.into(),
        }
    }
}

/// Sends `request` to the first of `addrs` that connects, over TLS named
/// `server_name` with `config` when both are given, else plain TCP, and
/// reads the answer within `timeout`. Each address is one connection: a
/// refused one is tried next, and a connection that opens is the attempt.
pub async fn send(
    addrs: &[SocketAddr],
    server_name: Option<&str>,
    config: Option<Arc<rustls::ClientConfig>>,
    request: &Request<'_>,
    timeout: Duration,
) -> Result<Answer, HttpError> {
    // The head carries `Authorization`: a keyless credential or the VAPID
    // JWT, so it is wiped when the exchange ends.
    let mut head = Zeroizing::new(String::with_capacity(512));
    let _ = write!(
        head,
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
        request.method, request.path, request.host_header
    );
    for (name, value) in request.headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    if let Some(body) = request.body {
        let _ = write!(head, "Content-Length: {}\r\n", body.len());
    }
    head.push_str("\r\n");
    let read_cap = request.max_response.saturating_add(64 << 10);
    let exchange = async {
        let mut last = None;
        for addr in addrs {
            let stream = match tokio::net::TcpStream::connect(addr).await {
                Ok(stream) => stream,
                Err(error) => {
                    last = Some(error.to_string());
                    continue;
                }
            };
            let raw = match (server_name, config.as_ref()) {
                (Some(name), Some(config)) => {
                    let name = rustls::pki_types::ServerName::try_from(name.to_owned())
                        .map_err(|error| HttpError::new(error.to_string()))?;
                    let stream = tokio_rustls::TlsConnector::from(Arc::clone(config))
                        .connect(name, stream)
                        .await
                        .map_err(|error| HttpError::new(error.to_string()))?;
                    exchange_on(stream, head.as_bytes(), request.body, read_cap)
                        .await
                        .map_err(|error| HttpError::new(error.to_string()))?
                }
                _ => exchange_on(stream, head.as_bytes(), request.body, read_cap)
                    .await
                    .map_err(|error| HttpError::new(error.to_string()))?,
            };
            return parse_response(&raw, request.max_response).map_err(HttpError::new);
        }
        Err(HttpError::new(last.unwrap_or_else(|| {
            "there is no address to connect to".to_owned()
        })))
    };
    tokio::time::timeout(timeout, exchange)
        .await
        .map_err(|_| HttpError::new(format!("no answer within {}s", timeout.as_secs())))?
}

async fn exchange_on<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    head: &[u8],
    body: Option<&[u8]>,
    cap: usize,
) -> io::Result<Vec<u8>> {
    stream.write_all(head).await?;
    if let Some(body) = body {
        stream.write_all(body).await?;
    }
    stream.flush().await?;
    let mut raw = Vec::new();
    let mut limited = (&mut stream).take(u64::try_from(cap).unwrap_or(u64::MAX));
    let mut chunk = [0_u8; 8 << 10];
    let mut framing = None;
    loop {
        // Stop as soon as the answer is complete. A peer that keeps the
        // connection open after its body would otherwise be waited out.
        if let Some((end, framing)) = framing
            && answer_complete(&raw, end, framing, cap)
        {
            return Ok(raw);
        }
        if raw.len() >= cap {
            return Ok(raw);
        }
        match limited.read(&mut chunk).await {
            Ok(0) => return Ok(raw),
            Ok(read) => raw.extend_from_slice(&chunk[..read]),
            // A TLS peer that closes without close_notify still gave its answer.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
                ) && !raw.is_empty() =>
            {
                return Ok(raw);
            }
            Err(error) => return Err(error),
        }
        if framing.is_none()
            && let Some(end) = head_end(&raw)
        {
            framing = Some((end, framing_of(&raw, end)));
        }
    }
}

/// Whether the answer in `raw`, whose head ends at `end`, has all its body.
fn answer_complete(raw: &[u8], end: usize, framing: Framing, cap: usize) -> bool {
    let start = end + 4;
    let body = &raw[start..];
    match framing {
        // A 1xx, 204 or 304 answer ends at the empty line after its head.
        Framing::NoBody => true,
        // Without a length or a last chunk, only the peer's close ends it.
        Framing::UntilEof => false,
        Framing::Chunked => chunked_complete(body),
        Framing::Length(length) => {
            // Past the caller's bound a body is cut, not read whole.
            body.len() >= length.min(cap.saturating_sub(start))
        }
    }
}

/// How an answer's body ends.
#[derive(Clone, Copy)]
enum Framing {
    /// A 1xx, 204 or 304 status: the head ends the answer, whatever its
    /// headers say (RFC 9112 §6.3).
    NoBody,
    /// No `Content-Length` and no chunked encoding: the peer's close.
    UntilEof,
    /// `Transfer-Encoding: chunked`: the last, zero-size chunk.
    Chunked,
    /// `Content-Length`: exactly that many bytes.
    Length(usize),
}

/// An answer's head, read once: the status line's code and the headers
/// that decide the body, plus `Retry-After`. The read loop takes how the
/// body ends from it, and [`parse_response`] takes the answer from it.
struct Head {
    /// The status line's code, when the head holds one.
    status: Option<u16>,
    /// `Transfer-Encoding` names chunked.
    chunked: bool,
    /// `Content-Length`, when it reads as a number.
    length: Option<usize>,
    /// `Retry-After` in seconds, capped at an hour.
    retry_after: Option<Duration>,
}

impl Head {
    /// Reads the head that ends at `end`, or `None` when it is not UTF-8.
    fn parse(raw: &[u8], end: usize) -> Option<Head> {
        let head = std::str::from_utf8(&raw[..end]).ok()?;
        let mut lines = head.split("\r\n");
        let mut head = Head {
            status: lines
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|code| code.parse().ok()),
            chunked: false,
            length: None,
            retry_after: None,
        };
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                let value = value.trim();
                match name.trim().to_ascii_lowercase().as_str() {
                    // A chunked body's length overrides any `Content-Length`.
                    "transfer-encoding" => {
                        head.chunked = value.to_ascii_lowercase().contains("chunked");
                    }
                    "content-length" => head.length = value.parse().ok(),
                    "retry-after" => {
                        head.retry_after = value
                            .parse::<u64>()
                            .ok()
                            .map(|seconds| Duration::from_secs(seconds.min(3600)));
                    }
                    _ => {}
                }
            }
        }
        Some(head)
    }

    /// How the body after this head ends.
    fn framing(&self) -> Framing {
        match self.status {
            // A 1xx, 204 or 304 answer has no body, its headers to the
            // contrary (RFC 9112 §6.3).
            Some(status) if (100..200).contains(&status) || status == 204 || status == 304 => {
                Framing::NoBody
            }
            _ if self.chunked => Framing::Chunked,
            _ => self.length.map_or(Framing::UntilEof, Framing::Length),
        }
    }
}

/// How the body after the head ending at `end` ends. A head that is not
/// UTF-8 tells nothing, so only the peer's close ends it.
fn framing_of(raw: &[u8], end: usize) -> Framing {
    Head::parse(raw, end).map_or(Framing::UntilEof, |head| head.framing())
}

/// Whether `body` holds a chunked body through its zero-size chunk and the
/// empty line after it, trailers included.
fn chunked_complete(mut body: &[u8]) -> bool {
    loop {
        let Some(end) = body.windows(2).position(|window| window == b"\r\n") else {
            return false;
        };
        let Ok(line) = std::str::from_utf8(&body[..end]) else {
            return false;
        };
        let Some(size) = line
            .split(';')
            .next()
            .and_then(|size| usize::from_str_radix(size.trim(), 16).ok())
        else {
            return false;
        };
        body = &body[end + 2..];
        if size == 0 {
            return body.starts_with(b"\r\n")
                || body.windows(4).any(|window| window == b"\r\n\r\n");
        }
        let Some(end) = size.checked_add(2).filter(|end| *end <= body.len()) else {
            return false;
        };
        body = &body[end..];
    }
}

fn head_end(raw: &[u8]) -> Option<usize> {
    raw.windows(4).position(|window| window == b"\r\n\r\n")
}

/// An HTTP/1.1 answer's status, `Retry-After` and body, chunked or not.
fn parse_response(raw: &[u8], max_response: usize) -> Result<Answer, String> {
    let end = head_end(raw).ok_or("the answer has no end of headers")?;
    let head = Head::parse(raw, end).ok_or("the headers are not UTF-8")?;
    let status = head.status.ok_or("the answer has no status")?;
    let body = &raw[end + 4..];
    // An answer larger than the caller's bound is cut, not an error: no
    // caller reads a body past its bound, and a push answer's body is
    // dropped.
    let cut = body.len() > max_response;
    let body = &body[..body.len().min(max_response)];
    if cut {
        return Ok(Answer {
            status,
            body: body.to_vec(),
            retry_after: head.retry_after,
        });
    }
    let body = match head.framing() {
        // A 1xx, 204 or 304 answer carries no body, whatever its headers
        // say it would.
        Framing::NoBody => Vec::new(),
        Framing::Chunked => dechunk(body, max_response)?,
        Framing::Length(length) if length <= body.len() => body[..length].to_vec(),
        Framing::Length(_) => return Err("the answer is shorter than its Content-Length".into()),
        Framing::UntilEof => body.to_vec(),
    };
    Ok(Answer {
        status,
        body,
        retry_after: head.retry_after,
    })
}

fn dechunk(mut body: &[u8], max_response: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let end = body
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or("a chunk has no size line")?;
        let size = std::str::from_utf8(&body[..end])
            .ok()
            .and_then(|line| usize::from_str_radix(line.split(';').next()?.trim(), 16).ok())
            .ok_or("a chunk's size is not hex")?;
        body = &body[end + 2..];
        if size == 0 {
            return Ok(out);
        }
        let end = size
            .checked_add(2)
            .filter(|end| *end <= body.len())
            .ok_or("a chunk is cut short")?;
        if &body[size..end] != b"\r\n" {
            return Err("a chunk does not end with CRLF".into());
        }
        if out.len().saturating_add(size) > max_response {
            return Err("the answer is too large".into());
        }
        out.extend_from_slice(&body[..size]);
        body = &body[end..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_reads_its_retry_after() {
        let answer = parse_response(
            b"HTTP/1.1 429 Too Many\r\nRetry-After: 120\r\nContent-Length: 2\r\n\r\nno",
            4096,
        )
        .unwrap();
        assert_eq!(answer.status, 429);
        assert_eq!(answer.retry_after, Some(Duration::from_secs(120)));
        assert_eq!(answer.body, b"no");
    }

    #[test]
    fn retry_after_is_capped_and_only_seconds() {
        let answer =
            parse_response(b"HTTP/1.1 429 x\r\nRetry-After: 999999\r\n\r\nbody", 4096).unwrap();
        assert_eq!(answer.retry_after, Some(Duration::from_secs(3600)));
        let answer = parse_response(
            b"HTTP/1.1 429 x\r\nRetry-After: Wed, 21 Oct 2015 07:28:00 GMT\r\n\r\nb",
            4096,
        )
        .unwrap();
        assert_eq!(answer.retry_after, None);
    }

    // RFC 9112 §6.3: a 1xx, 204 or 304 answer has no body whatever its
    // headers say, and a chunked body overrides a `Content-Length`.
    #[test]
    fn a_no_body_status_ends_at_its_head() {
        let framing = |answer: &str| {
            let raw = answer.as_bytes();
            let end = head_end(raw).unwrap();
            Head::parse(raw, end).unwrap().framing()
        };
        for status in [100, 101, 204, 304] {
            assert!(
                matches!(
                    framing(&format!(
                        "HTTP/1.1 {status} x\r\nContent-Length: 42\r\n\r\n"
                    )),
                    Framing::NoBody
                ),
                "{status} carries no body"
            );
        }
        assert!(matches!(
            framing("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 42\r\n\r\n"),
            Framing::Chunked
        ));
        assert!(matches!(
            framing("HTTP/1.1 200 OK\r\nContent-Length: 42\r\n\r\n"),
            Framing::Length(42)
        ));
        assert!(matches!(
            framing("HTTP/1.1 200 OK\r\n\r\n"),
            Framing::UntilEof
        ));
    }
}

#[cfg(test)]
mod server_tests {
    use tokio::net::TcpListener;

    use super::*;

    async fn serve(answer: Vec<u8>, delay: Duration) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut request).await;
            tokio::time::sleep(delay).await;
            let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, &answer).await;
        });
        addr
    }

    /// Writes a complete answer and then keeps the connection open for
    /// `hold`: a push service that does not close after its body.
    async fn serve_holding(answer: Vec<u8>, hold: Duration) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut request).await;
            let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, &answer).await;
            tokio::time::sleep(hold).await;
        });
        addr
    }

    fn request(path: &str) -> Request<'_> {
        Request {
            method: "POST",
            host_header: "fcm.googleapis.com",
            path,
            headers: &[],
            body: Some(b"{}"),
            max_response: 4096,
        }
    }

    #[tokio::test]
    async fn a_redirect_is_an_answer_not_a_follow() {
        let addr = serve(
            b"HTTP/1.1 301 Moved\r\nLocation: https://elsewhere.example/\r\nContent-Length: 0\r\n\r\n"
                .to_vec(),
            Duration::ZERO,
        )
        .await;
        let answer = send(&[addr], None, None, &request("/x"), Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(answer.status, 301);
        assert_eq!(answer.body.len(), 0);
    }

    // A push service answers 201 with no body and keeps the connection open.
    // The answer is complete at its `Content-Length`, so it arrives well
    // inside the timeout, not at the close.
    #[tokio::test]
    async fn an_answer_ends_at_its_length_not_the_close() {
        let addr = serve_holding(
            b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n".to_vec(),
            Duration::from_secs(2),
        )
        .await;
        let answer = send(
            &[addr],
            None,
            None,
            &request("/x"),
            Duration::from_millis(500),
        )
        .await
        .unwrap();
        assert_eq!(answer.status, 201);
        assert_eq!(answer.body, [0_u8; 0]);
    }

    #[tokio::test]
    async fn a_content_length_body_ends_at_its_length() {
        let addr = serve_holding(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
            Duration::from_secs(2),
        )
        .await;
        let answer = send(
            &[addr],
            None,
            None,
            &request("/x"),
            Duration::from_millis(500),
        )
        .await
        .unwrap();
        assert_eq!(answer.status, 200);
        assert_eq!(answer.body, b"ok");
    }

    #[tokio::test]
    async fn a_chunked_body_ends_at_its_last_chunk() {
        let addr = serve_holding(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n"
                .to_vec(),
            Duration::from_secs(2),
        )
        .await;
        let answer = send(
            &[addr],
            None,
            None,
            &request("/x"),
            Duration::from_millis(500),
        )
        .await
        .unwrap();
        assert_eq!(answer.status, 200);
        assert_eq!(answer.body, b"hello");
    }

    // RFC 9112 §6.3: a 304 ends at the empty line after its head, whatever
    // its `Content-Length` says (RFC 9110 lets a 304 carry one). A peer that
    // keeps the connection open is not waited out.
    #[tokio::test]
    async fn a_304_ends_at_its_head_not_its_content_length() {
        let addr = serve_holding(
            b"HTTP/1.1 304 Not Modified\r\nContent-Length: 42\r\n\r\n".to_vec(),
            Duration::from_secs(2),
        )
        .await;
        let answer = send(
            &[addr],
            None,
            None,
            &request("/x"),
            Duration::from_millis(500),
        )
        .await
        .unwrap();
        assert_eq!(answer.status, 304);
        assert_eq!(answer.body, [0_u8; 0]);
    }

    #[tokio::test]
    async fn a_204_ends_at_its_head() {
        let addr = serve_holding(
            b"HTTP/1.1 204 No Content\r\n\r\n".to_vec(),
            Duration::from_secs(2),
        )
        .await;
        let answer = send(
            &[addr],
            None,
            None,
            &request("/x"),
            Duration::from_millis(500),
        )
        .await
        .unwrap();
        assert_eq!(answer.status, 204);
        assert_eq!(answer.body, [0_u8; 0]);
    }

    #[tokio::test]
    async fn a_slow_answer_ends_at_its_timeout() {
        let addr = serve(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
            Duration::from_secs(2),
        )
        .await;
        let error = send(
            &[addr],
            None,
            None,
            &request("/x"),
            Duration::from_millis(50),
        )
        .await
        .unwrap_err();
        assert!(error.problem.contains("no answer"), "{error}");
    }

    #[tokio::test]
    async fn a_large_answer_is_cut_at_the_bound() {
        let mut answer = b"HTTP/1.1 200 OK\r\nContent-Length: 10485760\r\n\r\n".to_vec();
        answer.extend(std::iter::repeat_n(b'a', 128 << 10));
        let addr = serve(answer, Duration::ZERO).await;
        let answer = send(&[addr], None, None, &request("/x"), Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(answer.status, 200);
        assert_eq!(answer.body.len(), 4096);
    }

    // Review R1: one attempt is one connection. A caller's address list is
    // tried in order, and a successful send opens the server's connection
    // once: no probe holds a second one open.
    #[tokio::test]
    async fn a_send_opens_one_connection() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let accepted = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let counted = Arc::clone(&accepted);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                counted.fetch_add(1, Ordering::Relaxed);
                let mut request = [0_u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut request).await;
                let _ = tokio::io::AsyncWriteExt::write_all(
                    &mut stream,
                    b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n",
                )
                .await;
            }
        });
        // A port nothing listens on, refused at once, then the server's.
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        let answer = send(
            &[closed_addr, addr],
            None,
            None,
            &request("/x"),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(answer.status, 201);
        assert_eq!(
            accepted.load(Ordering::Relaxed),
            1,
            "one attempt is one connection"
        );
    }
}
