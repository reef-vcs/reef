//! gitoxide's smart HTTP client over hyper and rustls (ring).
//!
//! gitoxide's own curl client stops for ever when a server answers before an
//! upload ends, as a server may to a push. Here the connection runs on a
//! thread of its own: what the server sends is taken while the body is still
//! being written, and a writer whose connection has gone gets an error.
//!
//! Redirects follow `http.followRedirects`, never from `https` to `http`,
//! and only to a URL the settings allow. A request redirected to another
//! origin leaves its credentials behind, and the configured headers go to
//! the remote's own origin alone.

use std::fmt::Write as _;
use std::io::{self, BufRead, Read, Write};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use gix::bstr::BString;
use gix::error::ErrorExt as _;
use gix::protocol::transport::client::AuthenticationRequired;
use gix::protocol::transport::client::blocking_io::http::{
    GetResponse, Http, PostBodyDataKind, PostResponse,
};
use hyper::body::{Body as _, Bytes, Frame, Incoming, SizeHint};
use hyper::header;
use hyper_util::rt::TokioIo;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::net::TcpStream;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;

use super::Failure;
use super::settings::{self, CheckUrl, Redirects, Unsupported};

/// The most redirects one request follows, as curl does for git.
const MOST_REDIRECTS: usize = 20;
/// Chunks of an answer held before the reader must take one.
const HELD: usize = 16;

/// git's low-speed limit (`GIT_HTTP_LOW_SPEED_LIMIT` and `_TIME`), which
/// Reef sets for the git it runs.
#[derive(Clone, Copy, Debug)]
pub(super) struct LowSpeed {
    pub(super) bytes_per_second: u64,
    pub(super) window: Duration,
}

impl Default for LowSpeed {
    fn default() -> Self {
        LowSpeed {
            bytes_per_second: 1000,
            window: Duration::from_secs(60),
        }
    }
}

/// A client for the requests of one fetch.
pub(super) struct Client {
    shared: Arc<Shared>,
    runtime: Runtime,
}

/// What a request's thread reads and reports.
pub(super) struct Shared {
    settings: settings::Http,
    /// Asked of each URL a redirect moves the remote to.
    check_url: CheckUrl,
    low_speed: LowSpeed,
    /// The origin the remote's URL names: only it gets the configured
    /// headers.
    origin: Origin,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    tls: Option<Arc<rustls::ClientConfig>>,
    /// The base URL after a redirect.
    redirected: Option<String>,
    failure: Option<Failure>,
    /// The credentials sent, for no error to repeat.
    sent: Vec<String>,
    /// Whether the server that last refused a request got it without the
    /// request's credentials, a redirect having led to another origin.
    kept_back: bool,
}

/// Scheme, host and port: what credentials belong to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Origin {
    https: bool,
    host: String,
    port: u16,
}

/// A URL split as a request needs it. Its user information is dropped.
#[derive(Clone, Debug)]
struct Url {
    origin: Origin,
    /// Host and port as written, for `Host`.
    authority: String,
    /// Path and query, from the `/`.
    path: String,
}

impl Url {
    fn parse(text: &str) -> Option<Url> {
        let (scheme, rest) = text.split_once("://")?;
        let https = match scheme.to_ascii_lowercase().as_str() {
            "https" => true,
            "http" => false,
            _ => return None,
        };
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(end);
        let authority = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !port.ends_with(']') => (host, Some(port.parse().ok()?)),
            _ => (authority, None),
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() {
            return None;
        }
        let path = path.split('#').next().unwrap_or_default();
        let mut escaped = String::with_capacity(path.len() + 1);
        if !path.starts_with('/') {
            escaped.push('/');
        }
        for byte in path.bytes() {
            if byte.is_ascii_graphic() {
                escaped.push(char::from(byte));
            } else {
                let _ = write!(escaped, "%{byte:02X}");
            }
        }
        Some(Url {
            origin: Origin {
                https,
                host: host.to_ascii_lowercase(),
                port: port.unwrap_or(if https { 443 } else { 80 }),
            },
            authority: authority.to_owned(),
            path: escaped,
        })
    }

    fn text(&self) -> String {
        let scheme = if self.origin.https { "https" } else { "http" };
        format!("{scheme}://{}{}", self.authority, self.path)
    }

    /// `location` as a `Location` header of this URL's answer means it.
    fn join(&self, location: &str) -> Option<Url> {
        if location.contains("://") {
            return Url::parse(location);
        }
        let scheme = if self.origin.https { "https" } else { "http" };
        if let Some(rest) = location.strip_prefix("//") {
            return Url::parse(&format!("{scheme}://{rest}"));
        }
        let path = if location.starts_with('/') {
            location.to_owned()
        } else {
            let here = self.path.split('?').next().unwrap_or_default();
            let parent = here.rsplit_once('/').map_or("", |(parent, _)| parent);
            format!("{parent}/{location}")
        };
        Url::parse(&format!("{scheme}://{}{path}", self.authority))
    }
}

/// Whether both URLs name one scheme, host and port: where git sends the
/// password the remote's URL names.
pub(super) fn same_origin(one: &str, other: &str) -> bool {
    let origin = |text: &str| Url::parse(text).map(|url| url.origin);
    origin(one).is_some_and(|one| origin(other) == Some(one))
}

/// The user name `url` names, as written.
fn user_of(url: &str) -> Option<&str> {
    let authority = url.split_once("://")?.1.split(['/', '?', '#']).next()?;
    authority.rsplit_once('@').map(|(user, _)| user)
}

/// A request's body: held whole, so a redirect can send it again, or written
/// as it goes.
enum Upload {
    Whole(Option<Bytes>),
    Streamed(mpsc::Receiver<Bytes>),
}

impl hyper::body::Body for Upload {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        match &mut *self {
            Upload::Whole(bytes) => Poll::Ready(bytes.take().map(|bytes| Ok(Frame::data(bytes)))),
            Upload::Streamed(chunks) => chunks
                .poll_recv(context)
                .map(|chunk| chunk.map(|bytes| Ok(Frame::data(bytes)))),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Upload::Whole(bytes) => {
                SizeHint::with_exact(bytes.as_ref().map_or(0, |bytes| bytes.len() as u64))
            }
            Upload::Streamed(_) => SizeHint::default(),
        }
    }
}

/// Why a request has no answer to read.
enum Failed {
    /// 401, with what `WWW-Authenticate` said.
    Unauthorized(Vec<BString>),
    /// A redirect to a URL a setting that cannot be honoured applies to.
    Unsupported(Unsupported),
    With(String),
}

/// One request and where its answer goes.
pub(super) struct Exchange {
    post: bool,
    url: Url,
    base: String,
    headers: Vec<(String, String)>,
    upload: Upload,
    head: mpsc::Sender<Result<Vec<u8>, Failed>>,
    body: mpsc::Sender<io::Result<Bytes>>,
}

impl Client {
    /// A client for the remote at `url`.
    pub(super) fn new(
        url: &str,
        settings: settings::Http,
        check_url: CheckUrl,
        low_speed: LowSpeed,
    ) -> Result<Client, Failure> {
        let url = Url::parse(url)
            .ok_or_else(|| Failure::git("fatal: the remote's URL names no host".to_owned()))?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_io()
            .enable_time()
            .build()
            .map_err(|error| Failure::git(format!("fatal: cannot start: {error}")))?;
        Ok(Client {
            shared: Arc::new(Shared {
                settings,
                check_url,
                low_speed,
                origin: url.origin,
                state: Mutex::default(),
            }),
            runtime,
        })
    }

    /// Why the last request failed, taken.
    pub(super) fn failure(&self) -> FailureSlot {
        FailureSlot(Arc::clone(&self.shared))
    }

    /// Starts a request; the answer is read from what is returned.
    fn start(
        &self,
        post: bool,
        url: &str,
        base: &str,
        headers: Vec<(String, String)>,
        upload: Upload,
    ) -> (Head, Answer) {
        let streamed = matches!(upload, Upload::Streamed(_));
        let (head, head_of) = mpsc::channel(1);
        // While a body is still being written nobody reads the answer, and a
        // server that cannot send it stops taking the body.
        let (body, body_of) = mpsc::channel(if streamed {
            tokio::sync::Semaphore::MAX_PERMITS
        } else {
            HELD
        });
        let shared = Arc::clone(&self.shared);
        if let Some(url) = Url::parse(url) {
            let exchange = Exchange {
                post,
                url,
                base: base.to_owned(),
                headers,
                upload,
                head,
                body,
            };
            self.runtime.spawn(shared.run(exchange));
        } else {
            let why = Failed::With("fatal: the remote's URL names no host".to_owned());
            // The channel is new and holds one.
            let _ = head.try_send(Err(why));
        }
        (
            Head {
                from: Some(head_of),
                text: io::Cursor::new(Vec::new()),
                shared: Arc::clone(&self.shared),
            },
            Answer {
                from: body_of,
                chunk: Bytes::new(),
                shared: Arc::clone(&self.shared),
            },
        )
    }
}

/// The failure a client's requests met, outliving the client.
pub(super) struct FailureSlot(Arc<Shared>);

impl FailureSlot {
    pub(super) fn take(&self) -> Option<Failure> {
        self.0.lock().failure.take()
    }

    /// Whether the server that last refused never got the credentials.
    pub(super) fn kept_back(&self) -> bool {
        self.0.lock().kept_back
    }

    /// The `Authorization` values sent, without their scheme.
    pub(super) fn sent(&self) -> Vec<String> {
        self.0.lock().sent.clone()
    }
}

fn split_headers(headers: impl IntoIterator<Item = impl AsRef<str>>) -> Vec<(String, String)> {
    headers
        .into_iter()
        .filter_map(|header| {
            let (name, value) = header.as_ref().split_once(':')?;
            Some((name.trim().to_owned(), value.trim().to_owned()))
        })
        .collect()
}

impl Http for Client {
    type Headers = Head;
    type ResponseBody = Answer;
    type PostBody = Post;

    fn get(
        &mut self,
        url: &str,
        base_url: &str,
        headers: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> gix::Result<GetResponse<Head, Answer>> {
        let (headers, body) = self.start(
            false,
            url,
            base_url,
            split_headers(headers),
            Upload::Whole(None),
        );
        Ok(GetResponse { headers, body })
    }

    fn post(
        &mut self,
        url: &str,
        base_url: &str,
        headers: impl IntoIterator<Item = impl AsRef<str>>,
        body: PostBodyDataKind,
    ) -> gix::Result<PostResponse<Head, Answer, Post>> {
        let headers = split_headers(headers);
        if body == PostBodyDataKind::Unbounded {
            let (chunks, taken) = mpsc::channel(HELD);
            let (head, answer) = self.start(true, url, base_url, headers, Upload::Streamed(taken));
            return Ok(PostResponse {
                post_body: Post::Streamed(chunks),
                headers: head,
                body: answer,
            });
        }
        // Sent when the body has been written whole and dropped, which is
        // before the answer is read.
        let (head, head_of) = mpsc::channel(1);
        let (answer, answer_of) = mpsc::channel(HELD);
        let url = Url::parse(url)
            .ok_or_else(|| io::Error::other("the remote's URL names no host").raise())?;
        let exchange = Exchange {
            post: true,
            url,
            base: base_url.to_owned(),
            headers,
            upload: Upload::Whole(None),
            head,
            body: answer,
        };
        Ok(PostResponse {
            post_body: Post::Whole {
                written: Vec::new(),
                exchange: Some(Box::new(exchange)),
                shared: Arc::clone(&self.shared),
                runtime: self.runtime.handle().clone(),
            },
            headers: Head {
                from: Some(head_of),
                text: io::Cursor::new(Vec::new()),
                shared: Arc::clone(&self.shared),
            },
            body: Answer {
                from: answer_of,
                chunk: Bytes::new(),
                shared: Arc::clone(&self.shared),
            },
        })
    }

    fn configure(&mut self, _: &dyn std::any::Any) -> gix::Result {
        Ok(())
    }

    fn redirected_base_url(&self) -> Option<String> {
        self.shared.lock().redirected.clone()
    }
}

/// The body of a `POST`, as gitoxide writes it.
pub(super) enum Post {
    Whole {
        written: Vec<u8>,
        exchange: Option<Box<Exchange>>,
        shared: Arc<Shared>,
        runtime: tokio::runtime::Handle,
    },
    Streamed(mpsc::Sender<Bytes>),
}

impl Write for Post {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Post::Whole { written, .. } => written.extend_from_slice(bytes),
            Post::Streamed(chunks) => chunks
                .blocking_send(Bytes::copy_from_slice(bytes))
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?,
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Post {
    fn drop(&mut self) {
        if let Post::Whole {
            written,
            exchange,
            shared,
            runtime,
        } = self
            && let Some(mut exchange) = exchange.take()
        {
            exchange.upload = Upload::Whole(Some(std::mem::take(written).into()));
            runtime.spawn(Arc::clone(shared).run(*exchange));
        }
    }
}

/// An answer's header lines, `name: value`, once it has begun.
pub(super) struct Head {
    from: Option<mpsc::Receiver<Result<Vec<u8>, Failed>>>,
    text: io::Cursor<Vec<u8>>,
    shared: Arc<Shared>,
}

impl Read for Head {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        let held = self.fill_buf()?;
        let count = held.len().min(into.len());
        into[..count].copy_from_slice(&held[..count]);
        self.consume(count);
        Ok(count)
    }
}

impl BufRead for Head {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if let Some(mut from) = self.from.take() {
            match from.blocking_recv() {
                Some(Ok(text)) => self.text = io::Cursor::new(text),
                Some(Err(Failed::Unauthorized(www_authenticate))) => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        AuthenticationRequired { www_authenticate },
                    ));
                }
                Some(Err(Failed::Unsupported(unsupported))) => {
                    self.shared
                        .lock()
                        .failure
                        .get_or_insert_with(|| unsupported.into());
                    return Err(io::Error::other("a redirect the settings do not allow"));
                }
                Some(Err(Failed::With(why))) => return Err(self.shared.failed(why)),
                None => {
                    return Err(self
                        .shared
                        .failed("fatal: the remote end hung up unexpectedly".to_owned()));
                }
            }
        }
        self.text.fill_buf()
    }

    fn consume(&mut self, count: usize) {
        self.text.consume(count);
    }
}

/// An answer's body, as it arrives.
pub(super) struct Answer {
    from: mpsc::Receiver<io::Result<Bytes>>,
    chunk: Bytes,
    shared: Arc<Shared>,
}

impl Read for Answer {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        let held = self.fill_buf()?;
        let count = held.len().min(into.len());
        into[..count].copy_from_slice(&held[..count]);
        self.consume(count);
        Ok(count)
    }
}

impl BufRead for Answer {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        while self.chunk.is_empty() {
            match self.from.blocking_recv() {
                Some(Ok(chunk)) => self.chunk = chunk,
                Some(Err(error)) => return Err(self.shared.failed(error.to_string())),
                None => break,
            }
        }
        Ok(&self.chunk)
    }

    fn consume(&mut self, count: usize) {
        let _ = self.chunk.split_to(count);
    }
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps the first failure, git's words for it, and returns it.
    fn failed(&self, why: String) -> io::Error {
        self.lock()
            .failure
            .get_or_insert_with(|| Failure::git(why.clone()));
        io::Error::other(why)
    }

    fn tls(&self) -> Result<Arc<rustls::ClientConfig>, String> {
        if let Some(tls) = &self.lock().tls {
            return Ok(Arc::clone(tls));
        }
        let mut roots = rustls::RootCertStore::empty();
        match &self.settings.ca_info {
            Some(path) => {
                let certificates = CertificateDer::pem_file_iter(path)
                    .and_then(Iterator::collect::<Result<Vec<_>, _>>)
                    .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
                roots.add_parsable_certificates(certificates);
            }
            None => {
                roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
            }
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| error.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let config = Arc::new(config);
        self.lock().tls = Some(Arc::clone(&config));
        Ok(config)
    }

    /// Sends `exchange`, follows its redirects, and passes the answer on.
    async fn run(self: Arc<Self>, mut exchange: Exchange) {
        match self.answer(&mut exchange).await {
            Ok((response, connection)) => {
                let mut head = Vec::new();
                for (name, value) in response.headers() {
                    head.extend_from_slice(name.as_str().as_bytes());
                    head.extend_from_slice(b": ");
                    head.extend_from_slice(value.as_bytes());
                    head.push(b'\n');
                }
                // A reader that wants only the body has dropped the other.
                let _ = exchange.head.send(Ok(head)).await;
                self.pass_on(response.into_body(), &exchange.body).await;
                // A body the server no longer waits for is not sent on, so
                // its writer is not held.
                connection.abort();
            }
            Err(why) => {
                let _ = exchange.head.send(Err(why)).await;
            }
        }
    }

    /// Passes the answer's body on, ending one that stays too slow.
    async fn pass_on(&self, mut body: Incoming, to: &mpsc::Sender<io::Result<Bytes>>) {
        let LowSpeed {
            bytes_per_second,
            window,
        } = self.low_speed;
        let enough = bytes_per_second.saturating_mul(window.as_secs().max(1));
        let (mut since, mut taken) = (Instant::now(), 0_u64);
        loop {
            let next = std::future::poll_fn(|context| Pin::new(&mut body).poll_frame(context));
            let frame = tokio::time::timeout_at(since + window, next).await;
            if since.elapsed() >= window {
                if taken < enough {
                    let why = "fatal: the remote end hung up unexpectedly: operation too slow";
                    let _ = to.send(Err(io::Error::other(why))).await;
                    return;
                }
                (since, taken) = (Instant::now(), 0);
            }
            let item = match frame {
                Err(_) => continue,
                Ok(None) => return,
                Ok(Some(Err(error))) => {
                    let why = format!("fatal: the remote end hung up unexpectedly: {error}");
                    let _ = to.send(Err(io::Error::other(why))).await;
                    return;
                }
                Ok(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) => data,
                    Err(_) => continue,
                },
            };
            taken = taken.saturating_add(item.len() as u64);
            let waiting = Instant::now();
            if to.send(Ok(item)).await.is_err() {
                return;
            }
            // Time the reader took is not the server's.
            since += waiting.elapsed();
        }
    }

    /// The first answer that is not a redirect, and its connection's task.
    async fn answer(
        &self,
        exchange: &mut Exchange,
    ) -> Result<(hyper::Response<Incoming>, tokio::task::AbortHandle), Failed> {
        let follows = match self.settings.redirects {
            Redirects::Always => true,
            Redirects::Initial => !exchange.post,
            Redirects::Never => false,
        };
        let mut url = exchange.url.clone();
        let whole = match &exchange.upload {
            Upload::Whole(bytes) => Some(bytes.clone()),
            Upload::Streamed(_) => None,
        };
        let mut upload = std::mem::replace(&mut exchange.upload, Upload::Whole(None));
        // Whether every `Location` so far named a path alone.
        let mut relative = true;
        for _ in 0..=MOST_REDIRECTS {
            let (response, connection) = self.send(exchange, &url, upload).await?;
            let status = response.status().as_u16();
            if (200..300).contains(&status) {
                return Ok((response, connection));
            }
            connection.abort();
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok());
            let shown = base_shown(&url);
            let refused = || {
                Failed::With(format!(
                    "fatal: unable to access '{shown}': The requested URL returned error: {status}"
                ))
            };
            match (status, location) {
                (401, _) => {
                    self.lock().kept_back = url.origin != exchange.url.origin;
                    return Err(Failed::Unauthorized(
                        response
                            .headers()
                            .get_all(header::WWW_AUTHENTICATE)
                            .iter()
                            .map(|value| value.as_bytes().into())
                            .collect(),
                    ));
                }
                (404, _) if !exchange.post => {
                    return Err(Failed::With(format!(
                        "fatal: repository '{shown}' not found"
                    )));
                }
                (301 | 302 | 303 | 307 | 308, Some(location)) if follows => {
                    // Only these two keep a request's method and body.
                    let again = match &whole {
                        Some(bytes) if !exchange.post || matches!(status, 307 | 308) => {
                            Upload::Whole(bytes.clone())
                        }
                        _ => return Err(refused()),
                    };
                    let next = url.join(location).ok_or_else(refused)?;
                    if url.origin.https && !next.origin.https {
                        return Err(Failed::With(format!(
                            "fatal: unable to access '{shown}': refusing a redirect from https to http"
                        )));
                    }
                    let scheme = if next.origin.https { "https" } else { "http" };
                    if self.settings.no_redirect_to.contains(&scheme) {
                        return Err(Failed::With(format!(
                            "fatal: unable to access '{shown}': Protocol \"{scheme}\" disabled (in redirect)"
                        )));
                    }
                    relative &= !location.contains("://") && !location.starts_with("//");
                    self.move_base(exchange, &next, relative)?;
                    (url, upload) = (next, again);
                }
                _ => return Err(refused()),
            }
        }
        Err(Failed::With(format!(
            "fatal: unable to access '{}': too many redirects",
            base_shown(&url)
        )))
    }

    /// Takes the base URL a redirect to `next` moved the remote to: git
    /// insists that the rest of the URL stays, and keeps the user name while
    /// the redirects are `relative`.
    fn move_base(&self, exchange: &Exchange, next: &Url, relative: bool) -> Result<(), Failed> {
        let moved = || {
            let base = Url::parse(&exchange.base)?;
            let (from, to) = (exchange.url.text(), next.text());
            let tail = from.strip_prefix(&base.text())?;
            to.strip_suffix(tail).map(str::to_owned)
        };
        let unable = || {
            Failed::With(format!(
                "fatal: unable to update url base from redirection to '{}'",
                base_shown(next)
            ))
        };
        let mut base = moved().ok_or_else(unable)?;
        if relative && let Some(user) = user_of(&exchange.base) {
            base = base.replacen("://", &format!("://{user}@"), 1);
        }
        let parsed = gix::url::parse(base.as_str()).map_err(|_| unable())?;
        (self.check_url)(&parsed).map_err(Failed::Unsupported)?;
        self.lock().redirected = Some(base);
        Ok(())
    }

    /// One request on a connection of its own.
    async fn send(
        &self,
        exchange: &Exchange,
        url: &Url,
        upload: Upload,
    ) -> Result<(hyper::Response<Incoming>, tokio::task::AbortHandle), Failed> {
        let shown = base_shown(url);
        let unable =
            |why: String| Failed::With(format!("fatal: unable to access '{shown}': {why}"));
        let Origin { https, host, port } = &url.origin;
        let mut headers = hyper::HeaderMap::new();
        let mut set = |name: &str, value: &str| {
            let name = header::HeaderName::from_bytes(name.as_bytes()).ok()?;
            let value = header::HeaderValue::from_str(value).ok()?;
            headers.append(name, value);
            Some(())
        };
        set("Host", &url.authority);
        set(
            "User-Agent",
            self.settings
                .user_agent
                .as_deref()
                .unwrap_or(concat!("git/reef-", env!("CARGO_PKG_VERSION"))),
        );
        set("Accept", "*/*");
        for (name, value) in &exchange.headers {
            let own = name.eq_ignore_ascii_case("user-agent");
            let secret = name.eq_ignore_ascii_case("authorization");
            // gitoxide made this one for the URL the request began at.
            if own || (secret && url.origin != exchange.url.origin) {
                continue;
            }
            if secret && let Some((_, token)) = value.split_once(' ') {
                self.lock().sent.push(token.to_owned());
            }
            if name.eq_ignore_ascii_case("accept") {
                headers.remove(header::ACCEPT);
            }
            let (name, value) = (
                header::HeaderName::from_bytes(name.as_bytes()),
                header::HeaderValue::from_str(value),
            );
            if let (Ok(name), Ok(value)) = (name, value) {
                headers.append(name, value);
            }
        }
        if url.origin == self.origin {
            for line in &self.settings.extra_headers {
                let parts = line.split_once(':').and_then(|(name, value)| {
                    Some((
                        header::HeaderName::from_bytes(name.trim().as_bytes()).ok()?,
                        value.trim(),
                    ))
                });
                // The header may hold a token, so the line is not repeated.
                let (name, value) =
                    parts.ok_or_else(|| unable("an http.extraHeader is no header".to_owned()))?;
                // `name:` alone takes the header out, as curl reads it.
                if value.is_empty() {
                    headers.remove(name);
                    continue;
                }
                let value = header::HeaderValue::from_str(value)
                    .map_err(|_| unable("an http.extraHeader is no header".to_owned()))?;
                headers.append(name, value);
            }
        }
        let mut request = hyper::Request::new(upload);
        *request.method_mut() = if exchange.post {
            hyper::Method::POST
        } else {
            hyper::Method::GET
        };
        *request.uri_mut() = url
            .path
            .parse()
            .map_err(|_| unable("malformed URL".to_owned()))?;
        *request.headers_mut() = headers;

        let patient = matches!(request.body(), Upload::Streamed(_));
        let asked = async {
            let stream = TcpStream::connect((host.as_str(), *port))
                .await
                .map_err(|error| unable(connect_failure(host, *port, &error)))?;
            let _ = stream.set_nodelay(true);
            if *https {
                let tls = self.tls().map_err(unable)?;
                let name = ServerName::try_from(host.clone())
                    .map_err(|_| unable("the host is no server name".to_owned()))?;
                let stream = TlsConnector::from(tls)
                    .connect(name, stream)
                    .await
                    .map_err(|error| unable(format!("SSL certificate problem: {error}")))?;
                exchange_over(stream, request).await.map_err(unable)
            } else {
                exchange_over(stream, request).await.map_err(unable)
            }
        };
        // An upload takes as long as it takes; anything else has the
        // low-speed window to begin answering.
        if patient {
            return asked.await;
        }
        tokio::time::timeout(self.low_speed.window, asked)
            .await
            .unwrap_or_else(|_| Err(unable("Operation too slow".to_owned())))
    }
}

async fn exchange_over<S>(
    stream: S,
    request: hyper::Request<Upload>,
) -> Result<(hyper::Response<Incoming>, tokio::task::AbortHandle), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|error| format!("the remote end hung up unexpectedly: {error}"))?;
    let connection = tokio::spawn(connection).abort_handle();
    let response = sender
        .send_request(request)
        .await
        .map_err(|error| format!("Empty reply from server: {error}"))?;
    Ok((response, connection))
}

/// The remote's URL as git names it in an error: without the request's own
/// part.
fn base_shown(url: &Url) -> String {
    let text = url.text();
    let base = text
        .split_once("info/refs?")
        .map_or(text.as_str(), |(base, _)| base);
    let base = base
        .strip_suffix("git-upload-pack")
        .or_else(|| base.strip_suffix("git-receive-pack"))
        .unwrap_or(base);
    base.to_owned()
}

fn connect_failure(host: &str, port: u16, error: &io::Error) -> String {
    if error.to_string().contains("failed to lookup address") {
        format!("Could not resolve host: {host}")
    } else {
        format!("Failed to connect to {host} port {port}: {error}")
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    /// A server that answers `answer` to the headers of one request, reads no
    /// more, and keeps the connection until the test ends.
    fn answering(answer: Vec<u8>, hold: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut byte = [0];
            while !seen.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                seen.push(byte[0]);
            }
            stream.write_all(&answer).unwrap();
            std::thread::sleep(hold);
        });
        format!("http://127.0.0.1:{port}/repo.git")
    }

    fn client(url: &str, low_speed: LowSpeed) -> Client {
        let settings = settings::Http::default();
        Client::new(url, settings, Box::new(|_| Ok(())), low_speed).unwrap()
    }

    #[test]
    fn an_answer_sent_before_the_upload_ends_does_not_hold_it() {
        // More than a socket holds, both ways.
        let body = vec![b'x'; 16 << 20];
        let mut answer = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
        answer.push_str(std::str::from_utf8(&body).unwrap());
        let base = answering(answer.into_bytes(), Duration::from_secs(2));
        let mut client = client(&base, LowSpeed::default());
        let PostResponse {
            mut post_body,
            mut headers,
            body: mut answered,
        } = client
            .post(
                &format!("{base}/git-receive-pack"),
                &base,
                [] as [&str; 0],
                PostBodyDataKind::Unbounded,
            )
            .unwrap();
        let chunk = vec![0; 64 << 10];
        // Ends with an error when the connection goes, rather than never.
        let written = (0..2048).try_for_each(|_| post_body.write_all(&chunk));
        assert!(written.is_err(), "the server read none of it");
        drop(post_body);
        let mut head = String::new();
        headers.read_to_string(&mut head).unwrap();
        assert!(head.contains("content-length"), "{head}");
        let mut taken = Vec::new();
        answered.read_to_end(&mut taken).unwrap();
        assert_eq!(taken.len(), body.len());
    }

    #[test]
    fn an_answer_that_stays_slow_ends() {
        let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nslow".to_vec();
        let base = answering(answer, Duration::from_secs(20));
        let slow = LowSpeed {
            bytes_per_second: 1000,
            window: Duration::from_secs(1),
        };
        let mut client = client(&base, slow);
        let failure = client.failure();
        let GetResponse { mut body, .. } = client.get(&base, &base, [] as [&str; 0]).unwrap();
        let mut taken = Vec::new();
        body.read_to_end(&mut taken).unwrap_err();
        let why = failure.take().unwrap().text();
        assert!(why.contains("operation too slow"), "{why}");
    }

    #[test]
    fn a_redirect_is_read_against_the_url_it_answers() {
        let url = Url::parse("https://user:secret@Example.com/a/b/info/refs?service=x").unwrap();
        assert_eq!(url.origin.host, "example.com");
        assert!(!url.text().contains("secret"));
        for (location, expected) in [
            (
                "/c/info/refs?service=x",
                "https://Example.com/c/info/refs?service=x",
            ),
            ("//other.test/d", "https://other.test/d"),
            ("http://other.test:8/d", "http://other.test:8/d"),
            (
                "refs?service=y",
                "https://Example.com/a/b/info/refs?service=y",
            ),
        ] {
            assert_eq!(url.join(location).unwrap().text(), expected);
        }
        assert!(url.join("ftp://example.com/").is_none());
    }
}
