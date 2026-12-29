//! [`S3Bucket`]: the five operations over HTTP/1.1, signed with `SigV4`.

use std::future::Future;
use std::ops::Range;
use std::path::Path;
use std::pin::Pin;
use std::str::FromStr as _;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use http_body_util::{BodyExt as _, Full};
use hyper::body::Bytes;
use hyper::header::{
    CONTENT_LENGTH, CONTENT_RANGE, ETAG, HOST, HeaderMap, HeaderName, IF_MATCH, IF_NONE_MATCH,
    RANGE, TRANSFER_ENCODING,
};
use hyper::http::uri::Scheme;
use hyper::rt::ReadBufCursor;
use hyper::{Method, Request, StatusCode, Uri};
use hyper_util::client::legacy::Client as HyperClient;
use hyper_util::client::legacy::connect::{Connected, Connection, HttpConnector};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use jiff::Timestamp;
use quick_xml::events::Event;
use rustls::RootCertStore;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use zeroize::Zeroizing;

use super::sigv4::{self, Credentials};
use super::{Bucket, BucketError, Condition, Key, List, ListPage, Put};
use crate::config::{BucketConfig, Endpoint};

/// How long an unused connection is kept, under the idle timeouts servers and
/// load balancers commonly apply.
const POOL_IDLE: Duration = Duration::from_secs(15);

enum Http {
    Plain(HyperClient<HttpConnector, Full<Bytes>>),
    Tls(HyperClient<TlsConnector, Full<Bytes>>),
}

/// A bucket on an S3-compatible server. Each operation is one request; the
/// timeout and retries are [`super::Client`]'s.
pub struct S3Bucket {
    http: Http,
    endpoint: Endpoint,
    name: String,
    path_style: bool,
    region: String,
    credentials: Credentials,
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl S3Bucket {
    /// The bucket `config` names. Reads the credential files and, for an
    /// `https` endpoint, the root certificates.
    pub fn new(config: &BucketConfig) -> Result<Self, BucketError> {
        let endpoint = config
            .validate()
            .map_err(|error| BucketError::Setup(error.to_string()))?;
        let credentials = Credentials {
            access_key_id: read_secret(&config.access_key_id_file)?.to_string(),
            secret_access_key: read_secret(&config.secret_access_key_file)?,
        };
        let mut builder = HyperClient::builder(TokioExecutor::new());
        builder
            .pool_timer(TokioTimer::new())
            .pool_idle_timeout(POOL_IDLE);
        let http = if endpoint.scheme == Scheme::HTTPS {
            Http::Tls(builder.build(TlsConnector {
                config: Arc::new(tls_config(config.ca_file.as_deref())?),
            }))
        } else {
            Http::Plain(builder.build(HttpConnector::new()))
        };
        Ok(Self {
            http,
            endpoint,
            name: config.name.clone(),
            path_style: config.path_style,
            region: config.region.clone(),
            credentials,
        })
    }

    /// The `Host` and percent-encoded path of `key`, or of the bucket itself.
    fn target(&self, key: Option<&str>) -> (String, String) {
        let key = key.map(|key| sigv4::encode(key, true));
        let path = if self.path_style {
            let mut path = format!("/{}", sigv4::encode(&self.name, false));
            if let Some(key) = key {
                path.push('/');
                path.push_str(&key);
            }
            path
        } else {
            // The bucket's name is in the endpoint's authority already.
            format!("/{}", key.unwrap_or_default())
        };
        (self.endpoint.authority.as_str().to_owned(), path)
    }

    async fn send(
        &self,
        method: Method,
        key: Option<&str>,
        query: &[(&str, &str)],
        headers: &[(HeaderName, &str)],
        body: Bytes,
    ) -> Result<Answer, BucketError> {
        let (authority, mut path) = self.target(key);
        for (i, (name, value)) in query.iter().enumerate() {
            path.push(if i == 0 { '?' } else { '&' });
            path.push_str(&sigv4::encode(name, false));
            path.push('=');
            path.push_str(&sigv4::encode(value, false));
        }
        let setup = |error: String| BucketError::Setup(error);
        let uri = Uri::from_str(&format!(
            "{}://{authority}{path}",
            self.endpoint.scheme.as_str()
        ))
        .map_err(|error| setup(error.to_string()))?;
        let payload = sigv4::sha256_hex(&body);
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(HOST, authority)
            .header("x-amz-content-sha256", payload.as_str());
        for (name, value) in headers {
            request = request.header(name, *value);
        }
        let mut request = request
            .body(Full::new(body))
            .map_err(|error| setup(error.to_string()))?;
        // Signed with the machine's time, which the server compares with its own.
        sigv4::sign(
            &mut request,
            &payload,
            &self.credentials,
            &self.region,
            "s3",
            SystemTime::now(),
        )
        .map_err(setup)?;
        let response = match &self.http {
            Http::Plain(client) => client.request(request).await,
            Http::Tls(client) => client.request(request).await,
        }
        .map_err(|error| transport(&error))?;
        let (parts, body) = response.into_parts();
        let body = body
            .collect()
            .await
            .map_err(|error| transport(&error))?
            .to_bytes();
        Ok(Answer {
            status: parts.status,
            headers: parts.headers,
            body,
        })
    }
}

/// The error with its causes, which is where hyper says what happened.
fn transport(error: &dyn std::error::Error) -> BucketError {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    BucketError::Transport(text)
}

fn read_secret(path: &Path) -> Result<Zeroizing<String>, BucketError> {
    let text = Zeroizing::new(std::fs::read_to_string(path).map_err(|error| {
        BucketError::Setup(format!(
            "read the credential file {}: {error}",
            path.display()
        ))
    })?);
    let secret = text.trim();
    if secret.is_empty() {
        return Err(BucketError::Setup(format!(
            "the credential file {} is empty",
            path.display()
        )));
    }
    Ok(Zeroizing::new(secret.to_owned()))
}

/// TLS that verifies the endpoint against `ca_file`, or else the system's
/// roots, on ring.
fn tls_config(ca_file: Option<&Path>) -> Result<rustls::ClientConfig, BucketError> {
    let mut roots = RootCertStore::empty();
    if let Some(path) = ca_file {
        let unreadable = |error: String| {
            BucketError::Setup(format!("read bucket.ca_file {}: {error}", path.display()))
        };
        for certificate in
            CertificateDer::pem_file_iter(path).map_err(|error| unreadable(error.to_string()))?
        {
            roots
                .add(certificate.map_err(|error| unreadable(error.to_string()))?)
                .map_err(|error| unreadable(error.to_string()))?;
        }
    } else {
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    }
    if roots.is_empty() {
        return Err(BucketError::Setup(
            "no root certificate to verify the bucket's endpoint against".to_owned(),
        ));
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| BucketError::Setup(error.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

#[derive(Clone)]
struct TlsConnector {
    config: Arc<rustls::ClientConfig>,
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A TLS stream the pool accepts: `hyper-util` asks each connection to say
/// what it is, which `tokio-rustls`'s stream does not.
struct TlsIo(TokioIo<TlsStream<TcpStream>>);

impl Connection for TlsIo {
    fn connected(&self) -> Connected {
        Connected::new()
    }
}

impl hyper::rt::Read for TlsIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: ReadBufCursor<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buffer)
    }
}

impl hyper::rt::Write for TlsIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl tower::Service<Uri> for TlsConnector {
    type Response = TlsIo;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let config = Arc::clone(&self.config);
        Box::pin(async move {
            let host = uri
                .host()
                .ok_or("the endpoint names no host")?
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned();
            let port = uri.port_u16().unwrap_or(443);
            let tcp = TcpStream::connect((host.as_str(), port)).await?;
            tcp.set_nodelay(true)?;
            let name = ServerName::try_from(host)?;
            let stream = tokio_rustls::TlsConnector::from(config)
                .connect(name, tcp)
                .await?;
            Ok(TlsIo(TokioIo::new(stream)))
        })
    }
}

/// Calls `closed` as each element ends, with the names from the root to it and
/// the text directly in it.
fn read_xml(body: &[u8], mut closed: impl FnMut(&[String], &str)) -> Result<(), BucketError> {
    let malformed = |why: String| BucketError::Malformed(why);
    let text = std::str::from_utf8(body).map_err(|error| malformed(error.to_string()))?;
    let mut reader = quick_xml::Reader::from_str(text);
    let mut path: Vec<String> = Vec::new();
    let mut own = String::new();
    loop {
        match reader
            .read_event()
            .map_err(|error| malformed(error.to_string()))?
        {
            Event::Start(element) => {
                path.push(element.local_name().as_ref().to_owned());
                own.clear();
            }
            Event::Empty(element) => {
                path.push(element.local_name().as_ref().to_owned());
                closed(&path, "");
                path.pop();
            }
            Event::Text(text) => own.push_str(&text.xml10_content()),
            Event::CData(data) => own.push_str(&data),
            Event::GeneralRef(reference) => {
                if reference.is_char_ref() {
                    own.extend(
                        reference
                            .resolve_char_ref()
                            .map_err(|error| malformed(error.to_string()))?,
                    );
                } else {
                    own.push_str(
                        quick_xml::escape::resolve_xml_entity(&reference)
                            .ok_or_else(|| malformed("an entity XML does not define".to_owned()))?,
                    );
                }
            }
            Event::End(_) => {
                closed(&path, &own);
                path.pop();
                own.clear();
            }
            Event::Eof if path.is_empty() => return Ok(()),
            Event::Eof => return Err(malformed("the XML ends inside an element".to_owned())),
            Event::DocType(_) => return Err(malformed("a DOCTYPE".to_owned())),
            Event::Comment(_) | Event::Decl(_) | Event::PI(_) => {}
        }
    }
}

fn parse_list(body: &[u8]) -> Result<ListPage, BucketError> {
    let mut page = ListPage::default();
    let (mut key, mut modified, mut token) = (None, None, None);
    let (mut truncated, mut is_listing, mut broken) = (false, false, false);
    read_xml(body, |path, text| {
        let path: Vec<&str> = path.iter().map(String::as_str).collect();
        match path.as_slice() {
            ["ListBucketResult"] => is_listing = true,
            ["ListBucketResult", "Contents", "Key"] => key = Some(text.to_owned()),
            ["ListBucketResult", "Contents", "LastModified"] => {
                modified = text.parse::<Timestamp>().ok().map(SystemTime::from);
            }
            ["ListBucketResult", "Contents"] => match (key.take(), modified.take()) {
                (Some(key), Some(modified)) => page.keys.push((key, modified)),
                _ => broken = true,
            },
            ["ListBucketResult", "CommonPrefixes", "Prefix"] => page.prefixes.push(text.to_owned()),
            ["ListBucketResult", "IsTruncated"] => truncated = text == "true",
            ["ListBucketResult", "NextContinuationToken"] => token = Some(text.to_owned()),
            _ => {}
        }
    })?;
    if !is_listing || broken || (truncated && token.is_none()) {
        return Err(BucketError::Malformed("not a whole listing".to_owned()));
    }
    page.next = token.filter(|_| truncated);
    Ok(page)
}

/// S3's `<Error>` code and message, both empty when the body is not one.
fn error_of(body: &[u8]) -> (String, String) {
    let (mut code, mut message) = (String::new(), String::new());
    let read = read_xml(body, |path, text| match path {
        [root, name] if root == "Error" && name == "Code" => text.clone_into(&mut code),
        [root, name] if root == "Error" && name == "Message" => text.clone_into(&mut message),
        _ => {}
    });
    if read.is_err() {
        return Default::default();
    }
    (code, message)
}

fn refusal(answer: &Answer) -> BucketError {
    let (code, message) = error_of(&answer.body);
    BucketError::Status {
        status: answer.status.as_u16(),
        code,
        message,
    }
}

/// Refuses the body of a GET that may not be what was asked for: one that ends
/// only where the connection does, which a cut body passes for, or a 206 of
/// other bytes than `range`.
fn check_body(answer: &Answer, range: Option<&Range<u64>>) -> Result<(), BucketError> {
    let text = |name: HeaderName| answer.headers.get(name)?.to_str().ok();
    let chunked = text(TRANSFER_ENCODING)
        .is_some_and(|coding| coding.to_ascii_lowercase().ends_with("chunked"));
    if !chunked && !answer.headers.contains_key(CONTENT_LENGTH) {
        return Err(BucketError::Untrusted(
            "neither Content-Length nor chunked, so a cut body would pass for a whole one"
                .to_owned(),
        ));
    }
    let Some(asked) = range else {
        return Ok(());
    };
    let got = text(CONTENT_RANGE);
    // The range asked for, or as much of it as the object holds.
    let answers = got
        .and_then(|got| {
            let (span, total) = got.strip_prefix("bytes ")?.split_once('/')?;
            let (first, last) = span.split_once('-')?;
            let number = |text: &str| text.parse::<u64>().ok();
            let (first, last, total) = (number(first)?, number(last)?, number(total)?);
            Some(
                first == asked.start
                    && last == (asked.end - 1).min(total.checked_sub(1)?)
                    && last.checked_sub(first)? + 1 == answer.body.len() as u64,
            )
        })
        .unwrap_or(false);
    if answers {
        Ok(())
    } else {
        Err(BucketError::Untrusted(format!(
            "Content-Range {got:?} with {} bytes does not answer {asked:?}",
            answer.body.len()
        )))
    }
}

/// A 404 that says the key is missing, not the bucket.
fn no_such_key(answer: &Answer) -> bool {
    answer.status == StatusCode::NOT_FOUND && error_of(&answer.body).0 == "NoSuchKey"
}

fn etag(answer: &Answer) -> Result<String, BucketError> {
    answer
        .headers
        .get(ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .ok_or_else(|| BucketError::Malformed("no ETag".to_owned()))
}

#[async_trait]
impl Bucket for S3Bucket {
    async fn put(&self, key: &Key, bytes: Bytes, condition: Condition) -> Result<Put, BucketError> {
        let header = match &condition {
            Condition::None => None,
            Condition::IfNoneMatch => Some((IF_NONE_MATCH, "*")),
            Condition::IfMatch(tag) => Some((IF_MATCH, tag.as_str())),
        };
        let headers: Vec<_> = header.into_iter().collect();
        let answer = self
            .send(Method::PUT, Some(key.as_str()), &[], &headers, bytes)
            .await?;
        match answer.status {
            StatusCode::OK => Ok(Put::Created {
                etag: etag(&answer)?,
            }),
            StatusCode::PRECONDITION_FAILED => Ok(Put::PreconditionFailed),
            StatusCode::CONFLICT => Err(BucketError::Conflict),
            // AWS answers an `If-Match` of a key with no object this way.
            _ if matches!(condition, Condition::IfMatch(_)) && no_such_key(&answer) => {
                Ok(Put::PreconditionFailed)
            }
            _ => Err(refusal(&answer)),
        }
    }

    async fn get(
        &self,
        key: &Key,
        range: Option<Range<u64>>,
    ) -> Result<Option<(Bytes, String)>, BucketError> {
        let header = match &range {
            None => None,
            Some(range) if range.start < range.end => {
                Some(format!("bytes={}-{}", range.start, range.end - 1))
            }
            Some(range) => {
                return Err(BucketError::Setup(format!("an empty range {range:?}")));
            }
        };
        let headers: Vec<_> = header.iter().map(|r| (RANGE, r.as_str())).collect();
        let answer = self
            .send(Method::GET, Some(key.as_str()), &[], &headers, Bytes::new())
            .await?;
        let expected = if range.is_some() {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        };
        if answer.status == expected {
            check_body(&answer, range.as_ref())?;
            let etag = etag(&answer)?;
            Ok(Some((answer.body, etag)))
        } else if no_such_key(&answer) {
            Ok(None)
        } else if answer.status == StatusCode::OK {
            Err(BucketError::Malformed("the range was ignored".to_owned()))
        } else {
            Err(refusal(&answer))
        }
    }

    async fn head(&self, key: &Key) -> Result<Option<u64>, BucketError> {
        let answer = self
            .send(Method::HEAD, Some(key.as_str()), &[], &[], Bytes::new())
            .await?;
        match answer.status {
            StatusCode::OK => answer
                .headers
                .get(CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()?.parse().ok())
                .map(Some)
                .ok_or_else(|| BucketError::Malformed("no Content-Length".to_owned())),
            // A HEAD's answer has no body to say what is missing.
            StatusCode::NOT_FOUND => Ok(None),
            _ => Err(refusal(&answer)),
        }
    }

    async fn delete(&self, key: &Key) -> Result<(), BucketError> {
        let answer = self
            .send(Method::DELETE, Some(key.as_str()), &[], &[], Bytes::new())
            .await?;
        if matches!(answer.status, StatusCode::OK | StatusCode::NO_CONTENT) || no_such_key(&answer)
        {
            Ok(())
        } else {
            Err(refusal(&answer))
        }
    }

    async fn list(&self, request: &List<'_>) -> Result<ListPage, BucketError> {
        let delimiter = request.delimiter.map(String::from);
        let max_keys = request.max_keys.to_string();
        let mut query = vec![
            ("list-type", "2"),
            ("prefix", request.prefix),
            ("max-keys", max_keys.as_str()),
        ];
        if let Some(delimiter) = &delimiter {
            query.push(("delimiter", delimiter));
        }
        if let Some(start_after) = request.start_after {
            query.push(("start-after", start_after));
        }
        if let Some(continuation) = request.continuation {
            query.push(("continuation-token", continuation));
        }
        let answer = self
            .send(Method::GET, None, &query, &[], Bytes::new())
            .await?;
        if answer.status == StatusCode::OK {
            parse_list(&answer.body)
        } else {
            Err(refusal(&answer))
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use hyper::Response;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use prometheus_client::registry::Registry;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    use super::*;
    use crate::bucket::{BucketMetrics, Client};

    /// One answer the fake server gives.
    pub(in crate::bucket) struct Reply {
        status: u16,
        body: &'static str,
    }

    impl Reply {
        pub(in crate::bucket) fn status(status: u16) -> Self {
            Self { status, body: "" }
        }
    }

    /// An HTTP server on this machine that gives the queued answers in order,
    /// for what a real server cannot be made to say on demand.
    pub(in crate::bucket) struct FakeS3 {
        address: std::net::SocketAddr,
        requests: Arc<AtomicUsize>,
        seen: Arc<Mutex<Vec<String>>>,
        /// The certificate of a TLS server, in PEM.
        certificate: Option<String>,
        dir: tempfile::TempDir,
    }

    impl FakeS3 {
        pub(in crate::bucket) async fn start(replies: Vec<Reply>) -> Self {
            Self::serve(replies, None).await
        }

        async fn serve(replies: Vec<Reply>, tls: Option<(TlsAcceptor, String)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
            let requests = Arc::new(AtomicUsize::new(0));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let (acceptor, certificate) = tls.unzip();
            let (count, log) = (requests.clone(), seen.clone());
            tokio::spawn(async move {
                loop {
                    let (tcp, _) = listener.accept().await.unwrap();
                    let (replies, count, log) = (replies.clone(), count.clone(), log.clone());
                    let answer = service_fn(move |request: Request<hyper::body::Incoming>| {
                        count.fetch_add(1, Ordering::SeqCst);
                        log.lock().unwrap().push(format!(
                            "{} {} host={}",
                            request.method(),
                            request.uri(),
                            request.headers()[HOST].to_str().unwrap()
                        ));
                        let reply = replies.lock().unwrap().pop_front();
                        let reply = reply.unwrap_or_else(|| Reply::status(418));
                        async move {
                            Response::builder()
                                .status(reply.status)
                                .header(ETAG, "\"fake\"")
                                .body(Full::new(Bytes::from_static(reply.body.as_bytes())))
                        }
                    });
                    let acceptor = acceptor.clone();
                    tokio::spawn(async move {
                        let server = http1::Builder::new();
                        // A client that refuses the certificate ends here.
                        if let Some(acceptor) = acceptor {
                            if let Ok(stream) = acceptor.accept(tcp).await {
                                let _ = server.serve_connection(TokioIo::new(stream), answer).await;
                            }
                        } else {
                            let _ = server.serve_connection(TokioIo::new(tcp), answer).await;
                        }
                    });
                }
            });
            Self::at(address, requests, seen, certificate)
        }

        /// A server that writes exactly the queued bytes, one answer to a
        /// connection, and closes it: for framing an HTTP library would not
        /// produce.
        pub(in crate::bucket) async fn raw(answers: Vec<&'static str>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let requests = Arc::new(AtomicUsize::new(0));
            let count = requests.clone();
            tokio::spawn(async move {
                let mut answers = VecDeque::from(answers);
                loop {
                    let (tcp, _) = listener.accept().await.unwrap();
                    let mut tcp = BufReader::new(tcp);
                    // The whole request is read first: closing with bytes
                    // unread would reset the connection.
                    let (mut line, mut body) = (String::new(), 0);
                    while tcp.read_line(&mut line).await.unwrap() > 0 && !line.ends_with("\r\n\r\n")
                    {
                        if let Some(length) = line.lines().last().and_then(|header| {
                            header
                                .to_ascii_lowercase()
                                .strip_prefix("content-length: ")?
                                .parse()
                                .ok()
                        }) {
                            body = length;
                        }
                    }
                    tcp.read_exact(&mut vec![0; body]).await.unwrap();
                    count.fetch_add(1, Ordering::SeqCst);
                    let answer = answers.pop_front().unwrap_or("HTTP/1.1 418 \r\n\r\n");
                    tcp.write_all(answer.as_bytes()).await.unwrap();
                    tcp.shutdown().await.unwrap();
                }
            });
            Self::at(address, requests, Arc::default(), None)
        }

        fn at(
            address: std::net::SocketAddr,
            requests: Arc<AtomicUsize>,
            seen: Arc<Mutex<Vec<String>>>,
            certificate: Option<String>,
        ) -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("id"), "test-id\n").unwrap();
            std::fs::write(dir.path().join("key"), "test-key\n").unwrap();
            Self {
                address,
                requests,
                seen,
                certificate,
                dir,
            }
        }

        fn config(&self) -> BucketConfig {
            let scheme = if self.certificate.is_some() {
                "https"
            } else {
                "http"
            };
            BucketConfig {
                endpoint: format!("{scheme}://{}", self.address),
                name: "bucket".to_owned(),
                access_key_id_file: self.dir.path().join("id"),
                secret_access_key_file: self.dir.path().join("key"),
                ..BucketConfig::default()
            }
        }

        pub(in crate::bucket) fn bucket(&self) -> S3Bucket {
            S3Bucket::new(&self.config()).unwrap()
        }

        pub(in crate::bucket) fn requests(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }
    }

    /// A self-signed certificate for 127.0.0.1: its acceptor and its PEM.
    fn identity() -> (TlsAcceptor, String) {
        let certified = rcgen::generate_simple_self_signed(["127.0.0.1".to_owned()]).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![certified.cert.der().clone()],
                rustls::pki_types::PrivateKeyDer::try_from(certified.signing_key.serialize_der())
                    .unwrap(),
            )
            .unwrap();
        (TlsAcceptor::from(Arc::new(config)), certified.cert.pem())
    }

    #[tokio::test]
    async fn an_https_endpoint_is_verified_against_the_ca_file() {
        let (acceptor, certificate) = identity();
        let fake = FakeS3::serve(vec![Reply::status(204)], Some((acceptor, certificate))).await;
        let ca_file = fake.dir.path().join("ca.pem");
        let mut config = fake.config();
        config.ca_file = Some(ca_file.clone());

        std::fs::write(&ca_file, identity().1).unwrap();
        let error = S3Bucket::new(&config)
            .unwrap()
            .delete(&Key::new("k").unwrap())
            .await
            .unwrap_err();
        assert!(
            matches!(&error, BucketError::Transport(why) if why.contains("certificate")),
            "{error:?}"
        );
        assert_eq!(fake.requests(), 0, "nothing was sent to the wrong server");

        std::fs::write(&ca_file, fake.certificate.as_ref().unwrap()).unwrap();
        S3Bucket::new(&config)
            .unwrap()
            .delete(&Key::new("k").unwrap())
            .await
            .unwrap();
        assert_eq!(fake.requests(), 1);
    }

    #[tokio::test]
    async fn a_key_is_addressed_by_path_or_by_host() {
        let fake = FakeS3::start(vec![Reply::status(204)]).await;
        fake.bucket()
            .delete(&Key::new("a b/c+d").unwrap())
            .await
            .unwrap();
        let seen = fake.seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            [format!("DELETE /bucket/a%20b/c%2Bd host={}", fake.address)]
        );

        let mut config = fake.config();
        config.path_style = false;
        config.endpoint = "https://s3.example.com".to_owned();
        config.ca_file = Some(fake.dir.path().join("ca.pem"));
        std::fs::write(fake.dir.path().join("ca.pem"), identity().1).unwrap();
        let virtual_hosted = S3Bucket::new(&config).unwrap();
        assert_eq!(
            virtual_hosted.target(Some("a/b")),
            ("bucket.s3.example.com".to_owned(), "/a/b".to_owned())
        );
        assert_eq!(
            virtual_hosted.target(None),
            ("bucket.s3.example.com".to_owned(), "/".to_owned())
        );
    }

    #[tokio::test]
    async fn an_if_match_of_a_missing_key_is_a_failed_precondition() {
        const NO_KEY: &str = "<Error><Code>NoSuchKey</Code><Message>gone</Message></Error>";
        const NO_BUCKET: &str =
            "<Error><Code>NoSuchBucket</Code><Message>no &quot;bucket&quot;</Message></Error>";
        let reply = |body| Reply { status: 404, body };
        let fake = FakeS3::start(vec![reply(NO_KEY), reply(NO_BUCKET), reply(NO_BUCKET)]).await;
        let bucket = fake.bucket();
        let stale = || Condition::IfMatch("\"old\"".to_owned());

        let put = bucket
            .put(&Key::new("k").unwrap(), Bytes::new(), stale())
            .await;
        assert_eq!(put.unwrap(), Put::PreconditionFailed);

        let put = bucket
            .put(&Key::new("k").unwrap(), Bytes::new(), stale())
            .await;
        assert!(
            matches!(&put, Err(BucketError::Status { status: 404, code, message })
                if code == "NoSuchBucket" && message == "no \"bucket\""),
            "{put:?}"
        );
        // A missing bucket is not a missing key.
        assert!(bucket.get(&Key::new("k").unwrap(), None).await.is_err());
    }

    /// One GET through a [`Client`] of a server that answers `answer` to each
    /// attempt, and the requests it took.
    async fn get_of(
        answer: &'static str,
        range: Option<Range<u64>>,
    ) -> (Result<Option<(Bytes, String)>, BucketError>, usize) {
        let fake = FakeS3::raw(vec![answer; 3]).await;
        let metrics = BucketMetrics::register(&mut Registry::default());
        let client = Client::new(Arc::new(fake.bucket()), metrics);
        let got = client.get(&Key::new("k").unwrap(), range).await;
        (got, fake.requests())
    }

    macro_rules! answer {
        ($status:literal, $headers:literal, $body:literal) => {
            concat!(
                "HTTP/1.1 ",
                $status,
                "\r\nETag: \"e\"\r\nConnection: close\r\n",
                $headers,
                "\r\n",
                $body
            )
        };
    }

    #[tokio::test]
    async fn a_body_whose_end_cannot_be_known_is_refused_and_retried() {
        let (got, requests) = get_of(answer!("200 OK", "", "01234"), None).await;
        assert!(got.is_err(), "{got:?}");
        assert_eq!(requests, 3);

        let chunked = answer!(
            "200 OK",
            "Transfer-Encoding: chunked\r\n",
            "5\r\n01234\r\n0\r\n\r\n"
        );
        let (got, requests) = get_of(chunked, None).await;
        assert_eq!(got.unwrap().unwrap().0, "01234");
        assert_eq!(requests, 1);
    }

    #[tokio::test]
    async fn a_206_is_taken_only_for_the_bytes_asked_for() {
        for wrong in [
            // Other bytes.
            answer!(
                "206 Partial Content",
                "Content-Range: bytes 50-54/100\r\nContent-Length: 5\r\n",
                "56789"
            ),
            // Fewer than the object holds.
            answer!(
                "206 Partial Content",
                "Content-Range: bytes 0-2/100\r\nContent-Length: 3\r\n",
                "012"
            ),
            // A body shorter than its own Content-Range.
            answer!(
                "206 Partial Content",
                "Content-Range: bytes 0-4/100\r\nContent-Length: 3\r\n",
                "012"
            ),
            answer!("206 Partial Content", "Content-Length: 5\r\n", "01234"),
        ] {
            let (got, requests) = get_of(wrong, Some(0..5)).await;
            assert!(got.is_err(), "{wrong:?} gave {got:?}");
            assert_eq!(requests, 3, "{wrong:?}");
        }

        // The object ends inside the range.
        let tail = answer!(
            "206 Partial Content",
            "Content-Range: bytes 8-9/10\r\nContent-Length: 2\r\n",
            "89"
        );
        let (got, _) = get_of(tail, Some(8..20)).await;
        assert_eq!(got.unwrap().unwrap().0, "89");
    }

    #[test]
    fn a_listing_is_read_whole_or_refused() {
        let page = parse_list(
            br#"<?xml version="1.0" encoding="UTF-8"?>
            <ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
              <Name>b</Name><Prefix>p/</Prefix><IsTruncated>true</IsTruncated>
              <Contents><Key>p/a&amp;b&#x26;c</Key>
                <LastModified>2026-12-29T01:02:03.000Z</LastModified></Contents>
              <CommonPrefixes><Prefix>p/d/</Prefix></CommonPrefixes>
              <NextContinuationToken>next</NextContinuationToken>
            </ListBucketResult>"#,
        )
        .unwrap();
        assert_eq!(page.keys.len(), 1);
        assert_eq!(page.keys[0].0, "p/a&b&c");
        assert_eq!(
            page.keys[0].1,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_798_506_123)
        );
        assert_eq!(page.prefixes, ["p/d/"]);
        assert_eq!(page.next.as_deref(), Some("next"));

        for broken in [
            "",
            "<Error><Code>x</Code></Error>",
            "<ListBucketResult><Contents><Key>a</Key>",
            "<ListBucketResult><Contents><Key>a</Key></Contents></ListBucketResult>",
            "<ListBucketResult><IsTruncated>true</IsTruncated></ListBucketResult>",
        ] {
            assert!(
                matches!(
                    parse_list(broken.as_bytes()),
                    Err(BucketError::Malformed(_))
                ),
                "{broken}"
            );
        }
    }
}
