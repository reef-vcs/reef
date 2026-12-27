//! `MemoryStore`: the store protocol's reference server (R4.01, ADR 0127
//! decisions 8, 9 and 16).
//!
//! Every `reef.store.v1` RPC is served in memory over TLS on loopback, with
//! a generated ECDSA P-256 certificate pinned by SPKI, as the daemon's
//! remote listener does. Its tokens are fixed in its configuration and its
//! state lives behind one lock: it is correct and complete for the
//! conformance suite, not fast, and nobody runs it.

#![allow(
    clippy::needless_pass_by_value,
    clippy::too_many_lines,
    reason = "the services own the decoded request and pass it to one RPC's rules; each function is one RPC's rules"
)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use reef_api::store::auth::{
    AuthError, AuthLayer, Authenticator, Caller, Scope, ScopeAuthorizer, TokenState,
};
use reef_api::store::v1;
use reef_evidence::SigningKey;
use reef_evidence::sigstore::TrustedRoot;
use reef_objects::ObjectId;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tonic::transport::Server;
use tonic::transport::server::Connected;

use crate::conformance::{Control, Endpoint, Snapshot};
use crate::memory::handlers::Store;
pub(crate) use crate::memory::objects::{now_ms, ts};

mod attest;
mod fetch;
mod handlers;
mod log;
mod objects;
mod refs;

/// The largest object encoding, 16 MiB (ADR 0128 decision 2).
pub(crate) const MAX_OBJECT: usize = 16 << 20;
/// The largest part, and the largest object sent whole, 1 MiB.
pub(crate) const MAX_PART: usize = 1 << 20;
/// The most object or attestation bytes in one request or frame, 3 MiB.
pub(crate) const MAX_BATCH_BYTES: usize = 3 << 20;
/// The most entries of `PutObjects`' `objects` and `parts` together.
pub(crate) const MAX_BATCH_ENTRIES: usize = 4096;
/// The most ids one `CheckObjects` or `FetchObjects` request may name.
pub(crate) const MAX_CHECK_IDS: usize = 10_000;
/// The most `FetchCommits` wants or haves.
pub(crate) const MAX_COMMIT_IDS: usize = 1024;
/// The most `FetchObjects` haves.
pub(crate) const MAX_HAVE_IDS: usize = 16;
/// The most attestations in one `PutAttestations` call.
pub(crate) const MAX_ATTESTATIONS: usize = 50;
/// The most witnesses a store keeps per attestation.
pub(crate) const MAX_WITNESSES: usize = 16;
/// The most witnesses a response carries per attestation.
pub(crate) const MAX_RESPONSE_WITNESSES: usize = 4;
/// The most updates one `UpdateRefs` call may carry.
pub(crate) const MAX_REF_UPDATES: usize = 1000;
/// The most entries `REF_MOVED` and `OBJECTS_MISSING` metadata carry, because
/// `grpc-status-details-bin` is an HTTP/2 trailer.
pub(crate) const MAX_METADATA_ENTRIES: usize = 20;
/// The longest `UpdateRefs` description, in bytes.
pub(crate) const MAX_DESCRIPTION_BYTES: usize = 1024;
/// The longest `reef-agent` value, in bytes.
pub(crate) const MAX_AGENT_BYTES: usize = 256;
/// How long an object reported present or accepted is kept, at least.
pub(crate) const RETAIN_MS: i64 = 24 * 60 * 60 * 1000;
/// How often an idle subscription sends an empty keepalive frame.
pub(crate) const KEEPALIVE: Duration = Duration::from_secs(15);
/// How many operations behind a subscription may be.
pub(crate) const MAX_BEHIND: u64 = 10_000;
/// The default and largest page sizes.
pub(crate) const PAGE_DEFAULT: usize = 100;
/// The largest page size.
pub(crate) const PAGE_MAX: usize = 1000;

/// Why `MemoryStore` could not start.
#[derive(Debug)]
pub struct StoreError(String);

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StoreError {}

/// One ref's key: a bookmark name or a change id.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum RefKey {
    /// A bookmark name.
    Bookmark(String),
    /// A 32-hex change id.
    ChangeId(String),
}

impl RefKey {
    /// The ref as the protocol names it: `bookmark:<name>` or
    /// `change:<change id>`.
    pub(crate) fn label(&self) -> String {
        match self {
            RefKey::Bookmark(name) => format!("bookmark:{name}"),
            RefKey::ChangeId(id) => format!("change:{id}"),
        }
    }

    /// The ref as a wire message.
    pub(crate) fn wire(&self) -> v1::Ref {
        v1::Ref {
            name: Some(match self {
                RefKey::Bookmark(name) => v1::r#ref::Name::Bookmark(name.clone()),
                RefKey::ChangeId(id) => v1::r#ref::Name::ChangeId(id.clone()),
            }),
        }
    }

    /// The ref `wire` names, when it is well formed.
    pub(crate) fn from_wire(wire: &v1::Ref) -> Option<RefKey> {
        match wire.name.as_ref()? {
            v1::r#ref::Name::Bookmark(name) if is_bookmark_ref(name) => {
                Some(RefKey::Bookmark(name.clone()))
            }
            v1::r#ref::Name::ChangeId(id) if is_lower_hex(id, 32) => {
                Some(RefKey::ChangeId(id.clone()))
            }
            _ => None,
        }
    }
}

/// Whether `name` is a repository name: one to four segments joined by `/`,
/// each matching `[a-z0-9][a-z0-9._-]{0,62}`.
pub(crate) fn is_repository_name(name: &str) -> bool {
    !name.is_empty()
        && name.split('/').count() <= 4
        && name.split('/').all(|segment| {
            let mut bytes = segment.bytes();
            bytes
                .next()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                && segment.len() <= 63
                && bytes.all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
                })
        })
}

/// Whether `name` is a bookmark name: non-empty UTF-8 of at most 255 bytes
/// with no control characters. `/` and other visible characters are allowed,
/// as jj and git accept `feature/x`.
pub(crate) fn is_bookmark_ref(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && !name.chars().any(char::is_control)
}

/// Whether `text` is `len` lowercase hex digits.
pub(crate) fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The 32-byte object id `text` is, when it is 64 lowercase hex digits.
pub(crate) fn parse_object_id(text: &str) -> Option<ObjectId> {
    if !is_lower_hex(text, 64) {
        return None;
    }
    let mut bytes = [0u8; 32];
    for (index, pair) in text.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        bytes[index] = u8::try_from(hi * 16 + lo).ok()?;
    }
    ObjectId::from_bytes(&bytes).ok()
}

/// One ref the store holds.
#[derive(Clone)]
pub(crate) struct RefEntry {
    pub(crate) commit_id: String,
    pub(crate) visibility: v1::Visibility,
    pub(crate) updated_sequence: u64,
}

/// One object the store holds.
#[derive(Clone)]
pub(crate) struct StoredObject {
    pub(crate) encoding: Arc<[u8]>,
    pub(crate) retained_until_ms: i64,
}

/// One caller's partial upload of one larger object.
#[derive(Clone)]
pub(crate) struct Partial {
    pub(crate) bytes: Vec<u8>,
    pub(crate) size: u64,
    pub(crate) retained_until_ms: i64,
}

/// One witness the store holds, with the key id `check_witness` computed.
#[derive(Clone)]
pub(crate) struct StoredWitness {
    pub(crate) key_id: String,
    pub(crate) envelope: Vec<u8>,
    pub(crate) public_key: Vec<u8>,
}

/// One attestation the store holds.
#[derive(Clone)]
pub(crate) struct StoredAtt {
    pub(crate) id: String,
    pub(crate) sequence: u64,
    pub(crate) added_at_ms: i64,
    pub(crate) envelope: Vec<u8>,
    pub(crate) public_key: Vec<u8>,
    pub(crate) certificate: Vec<u8>,
    pub(crate) issuer_public_key: Vec<u8>,
    /// In the order stored; one per key id, at most 16.
    pub(crate) witnesses: Vec<StoredWitness>,
    pub(crate) change_ids: Vec<String>,
    pub(crate) subject_key: String,
    pub(crate) subject_hex: String,
    pub(crate) predicate_type: String,
}

/// One store repository's state.
#[derive(Default)]
pub(crate) struct Repo {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) object_format: u32,
    pub(crate) created_at_ms: i64,
    pub(crate) default_bookmark: String,
    pub(crate) head_sequence: u64,
    pub(crate) attestation_sequence: u64,
    pub(crate) operations: Vec<v1::StoreOperation>,
    pub(crate) refs: BTreeMap<RefKey, RefEntry>,
    pub(crate) objects: HashMap<ObjectId, StoredObject>,
    /// Keyed by the token whose upload it is and the object id.
    pub(crate) partials: HashMap<(String, ObjectId), Partial>,
    pub(crate) attestations: Vec<StoredAtt>,
    pub(crate) protected_bookmarks: HashSet<String>,
    /// Objects whose whole closure was checked complete since the last
    /// collection. Adding objects never makes a complete object incomplete.
    pub(crate) complete: Mutex<HashSet<ObjectId>>,
}

impl Clone for Repo {
    fn clone(&self) -> Self {
        Repo {
            id: self.id.clone(),
            name: self.name.clone(),
            object_format: self.object_format,
            created_at_ms: self.created_at_ms,
            default_bookmark: self.default_bookmark.clone(),
            head_sequence: self.head_sequence,
            attestation_sequence: self.attestation_sequence,
            operations: self.operations.clone(),
            refs: self.refs.clone(),
            objects: self.objects.clone(),
            partials: self.partials.clone(),
            attestations: self.attestations.clone(),
            protected_bookmarks: self.protected_bookmarks.clone(),
            complete: Mutex::new(
                self.complete
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone(),
            ),
        }
    }
}

/// The store's persistent state: what a snapshot captures and a restore
/// rolls back.
#[derive(Clone)]
pub(crate) struct Data {
    pub(crate) epoch: u64,
    pub(crate) next_repo: u64,
    pub(crate) repos: BTreeMap<String, Repo>,
    pub(crate) clock_offset: Duration,
}

impl Data {
    /// The repository `reference` names, by 16-hex id or by name.
    pub(crate) fn repo_id(&self, reference: &str) -> Option<String> {
        if self.repos.contains_key(reference) {
            return Some(reference.to_owned());
        }
        self.repos
            .values()
            .find(|repo| repo.name == reference)
            .map(|repo| repo.id.clone())
    }
}

/// State shared by the services, the test hooks and the server.
pub(crate) struct Shared {
    pub(crate) data: Mutex<Data>,
    pub(crate) signing: SigningKey,
    /// The root Sigstore-certified attestations are checked against.
    pub(crate) trusted_root: Arc<TrustedRoot>,
    pub(crate) subscription_limit: usize,
    pub(crate) subscriptions: AtomicUsize,
    /// Bumped on every change a subscriber should look at.
    pub(crate) version: watch::Sender<u64>,
    /// Bumped by `Control::keepalive_now`; every subscription wakes and
    /// sends a keepalive frame.
    pub(crate) keepalive: watch::Sender<u64>,
    /// Bumped by `Control::advance_clock`; every subscription wakes and
    /// checks its store-clock keepalive interval.
    pub(crate) clock: watch::Sender<u64>,
    /// Set on shutdown so live subscriptions end and release their streams.
    pub(crate) shutdown: watch::Sender<bool>,
    /// Frame byte limit from `Control::set_frame_bytes`; 0 means none.
    pub(crate) frame_bytes: AtomicUsize,
    /// Frame cut from `Control::cut_after`; `usize::MAX` means none.
    pub(crate) cut_after: AtomicUsize,
}

impl Shared {
    pub(crate) fn lock(&self) -> MutexGuard<'_, Data> {
        self.data.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn bump(&self) {
        self.version.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// Moves the store clock and wakes subscriptions to check keepalives.
    pub(crate) fn advance_clock(&self, by: Duration) {
        self.lock().clock_offset += by;
        self.clock.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// The store's current time, in unix milliseconds.
    pub(crate) fn now_ms(&self) -> i64 {
        let offset = self.lock().clock_offset;
        now_ms(offset)
    }

    /// The frame budget for whole objects.
    pub(crate) fn frame_budget(&self) -> usize {
        match self.frame_bytes.load(Ordering::Relaxed) {
            0 => MAX_BATCH_BYTES,
            limit => limit.min(MAX_BATCH_BYTES),
        }
    }

    /// How many frames a fetch stream sends before a simulated cut.
    pub(crate) fn cut_after(&self) -> Option<usize> {
        match self.cut_after.load(Ordering::Relaxed) {
            usize::MAX => None,
            frames => Some(frames),
        }
    }
}

/// A reference store for the conformance suite, in memory.
#[derive(Clone)]
pub struct MemoryStore {
    inner: Arc<Inner>,
}

struct Inner {
    shared: Arc<Shared>,
    endpoint: Endpoint,
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl MemoryStore {
    /// A builder for a store with its fixed tokens.
    pub fn builder() -> MemoryStoreBuilder {
        MemoryStoreBuilder::default()
    }

    /// Where the store listens and how the suite controls it.
    pub fn endpoint(&self) -> Endpoint {
        self.inner.endpoint.clone()
    }

    /// The store's test hooks for the suite.
    pub fn control(&self) -> Arc<dyn Control> {
        Arc::new(self.clone())
    }

    /// A snapshot of the store's state, which [`MemoryStore::simulate_restore`]
    /// rolls back to and raises the epoch for.
    pub fn snapshot(&self) -> Snapshot {
        Snapshot::new(self.inner.shared.lock().clone())
    }

    /// Rolls the store back to `snapshot` and raises its epoch by one
    /// (ADR 0127 decision 13).
    pub fn simulate_restore(&self, snapshot: Snapshot) {
        restore(&self.inner.shared, &snapshot);
    }

    /// Stops the store, waiting for its server task. Live subscriptions end
    /// with their streams closed so the graceful shutdown can finish.
    pub async fn shutdown(&self) {
        self.inner.shared.shutdown.send_replace(true);
        if let Some(sender) = self
            .inner
            .shutdown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = sender.send(());
        }
        let join = self
            .inner
            .join
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(join) = join {
            let _ = join.await;
        }
    }
}

/// Configures a [`MemoryStore`] before it starts.
#[derive(Default)]
pub struct MemoryStoreBuilder {
    tokens: Vec<(String, Scope)>,
    subscription_limit: Option<usize>,
    trusted_root: Option<String>,
    unreferenced_object_quota: Option<usize>,
}

impl MemoryStoreBuilder {
    /// Adds a fixed token of `scope`.
    #[must_use]
    pub fn token(mut self, token: &str, scope: Scope) -> Self {
        self.tokens.push((token.to_owned(), scope));
        self
    }

    /// Sets how many subscriptions the store serves at once (default 64).
    #[must_use]
    pub fn subscription_limit(mut self, limit: usize) -> Self {
        self.subscription_limit = Some(limit);
        self
    }

    /// Sets the `trusted_root.json` Sigstore-certified attestations are checked
    /// against (default: the public-good root `reef-evidence` embeds).
    #[must_use]
    pub fn sigstore_trusted_root(mut self, json: impl Into<String>) -> Self {
        self.trusted_root = Some(json.into());
        self
    }

    /// Refuses `PutObjects` with `RESOURCE_EXHAUSTED`, `limit`
    /// `unanchored_objects`, while the repository holds `n` or more objects
    /// reached by no ref (off by default; R4.02, ADR 0129 decision 10).
    #[must_use]
    pub fn unreferenced_object_quota(mut self, n: usize) -> Self {
        self.unreferenced_object_quota = Some(n);
        self
    }

    /// Starts the store on a loopback port.
    pub async fn start(self) -> Result<MemoryStore, StoreError> {
        let _ = self.unreferenced_object_quota;
        let (private, _) =
            SigningKey::generate().map_err(|error| StoreError(format!("signing key: {error}")))?;
        let signing = SigningKey::from_pkcs8_pem(&private)
            .map_err(|error| StoreError(format!("signing key: {error}")))?;
        let trusted_root = match self.trusted_root {
            Some(json) => {
                TrustedRoot::from_json(json.as_bytes(), "the configured Sigstore trusted root")
            }
            None => TrustedRoot::embedded(),
        }
        .map_err(|error| StoreError(format!("Sigstore trusted root: {error}")))?;
        let tokens = self
            .tokens
            .into_iter()
            .map(|(token, scope)| {
                (
                    token.clone(),
                    Caller {
                        token_id: token_id_of(&token),
                        identity_id: None,
                        scope,
                    },
                )
            })
            .collect();
        let shared = Arc::new(Shared {
            data: Mutex::new(Data {
                epoch: 1,
                next_repo: 1,
                repos: BTreeMap::new(),
                clock_offset: Duration::ZERO,
            }),
            signing,
            trusted_root: Arc::new(trusted_root),
            subscription_limit: self.subscription_limit.unwrap_or(64),
            subscriptions: AtomicUsize::new(0),
            version: watch::channel(0).0,
            keepalive: watch::channel(0).0,
            clock: watch::channel(0).0,
            shutdown: watch::channel(false).0,
            frame_bytes: AtomicUsize::new(0),
            cut_after: AtomicUsize::new(usize::MAX),
        });
        let (cert_der, key_der, pin) = certificate()?;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .map_err(|error| StoreError(format!("TLS versions: {error}")))?
            .with_no_client_auth()
            .with_single_cert(
                vec![cert_der],
                rustls::pki_types::PrivateKeyDer::Pkcs8(
                    rustls::pki_types::PrivatePkcs8KeyDer::from(key_der),
                ),
            )
            .map_err(|error| StoreError(format!("TLS certificate: {error}")))?;
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(tls));
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|error| StoreError(format!("bind: {error}")))?;
        let addr: SocketAddr = listener
            .local_addr()
            .map_err(|error| StoreError(format!("local address: {error}")))?;
        let incoming = {
            use tonic::codegen::tokio_stream::StreamExt as _;
            use tonic::codegen::tokio_stream::wrappers::TcpListenerStream;
            TcpListenerStream::new(listener).then(move |stream| {
                let acceptor = acceptor.clone();
                async move { acceptor.accept(stream?).await.map(TlsConn) }
            })
        };
        let auth = AuthLayer::new(
            Arc::new(TokenAuthenticator { tokens }),
            Arc::new(ScopeAuthorizer),
        );
        let handler = Store {
            shared: Arc::clone(&shared),
        };
        let object_service = v1::object_service_server::ObjectServiceServer::new(handler.clone())
            .accept_compressed(tonic::codec::CompressionEncoding::Zstd)
            .send_compressed(tonic::codec::CompressionEncoding::Zstd);
        let router = Server::builder()
            .layer(auth)
            .add_service(v1::repository_service_server::RepositoryServiceServer::new(
                handler.clone(),
            ))
            .add_service(object_service)
            .add_service(v1::ref_service_server::RefServiceServer::new(
                handler.clone(),
            ))
            .add_service(v1::log_service_server::LogServiceServer::new(
                handler.clone(),
            ))
            .add_service(v1::attestation_service_server::AttestationServiceServer::new(handler));
        let (tx, rx) = oneshot::channel::<()>();
        let join = tokio::spawn(async move {
            let _ = router
                .serve_with_incoming_shutdown(incoming, async move {
                    let _ = rx.await;
                })
                .await;
        });
        let control: Arc<dyn Control> = Arc::new(StoreControl {
            shared: Arc::clone(&shared),
        });
        let endpoint = Endpoint::new(format!("https://{addr}"), pin).with_control(control);
        Ok(MemoryStore {
            inner: Arc::new(Inner {
                shared,
                endpoint,
                shutdown: Mutex::new(Some(tx)),
                join: Mutex::new(Some(join)),
            }),
        })
    }
}

/// A TLS connection handed to tonic, with no connection info to expose.
struct TlsConn(tokio_rustls::server::TlsStream<TcpStream>);

impl Connected for TlsConn {
    type ConnectInfo = ();

    fn connect_info(&self) -> Self::ConnectInfo {}
}

impl AsyncRead for TlsConn {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for TlsConn {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

/// `token`'s id: the 16 hex digits after `reef_` in a `reef_<id>_<secret>`
/// token, or the token itself when it has another form.
fn token_id_of(token: &str) -> String {
    let rest = token.strip_prefix("reef_").unwrap_or(token);
    rest.split('_')
        .next()
        .filter(|id| !id.is_empty())
        .unwrap_or(rest)
        .to_owned()
}

/// The fixed tokens' authenticator.
struct TokenAuthenticator {
    tokens: HashMap<String, Caller>,
}

impl Authenticator for TokenAuthenticator {
    fn authenticate(&self, bearer: &str) -> Result<Caller, AuthError> {
        self.tokens
            .get(bearer)
            .cloned()
            .ok_or(AuthError::TokenInvalid {
                state: TokenState::Unknown,
            })
    }
}

/// Generates the loopback listener's ECDSA P-256 certificate and its SPKI
/// pin: `(certificate DER, private key DER, "sha256:<hex>")`.
fn certificate() -> Result<(rustls::pki_types::CertificateDer<'static>, Vec<u8>, String), StoreError>
{
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|error| StoreError(format!("certificate key: {error}")))?;
    let params =
        rcgen::CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
            .map_err(|error| StoreError(format!("certificate parameters: {error}")))?;
    let cert = params
        .self_signed(&key)
        .map_err(|error| StoreError(format!("self-signed certificate: {error}")))?;
    let der = cert.der().clone();
    let end_entity = webpki::EndEntityCert::try_from(&der)
        .map_err(|error| StoreError(format!("certificate parse: {error}")))?;
    let digest = ring::digest::digest(
        &ring::digest::SHA256,
        end_entity.subject_public_key_info().as_ref(),
    );
    let hex = digest
        .as_ref()
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            use fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        });
    Ok((der, key.serialize_der(), format!("sha256:{hex}")))
}

impl Control for MemoryStore {
    fn advance_clock(&self, by: Duration) -> bool {
        self.inner.shared.advance_clock(by);
        true
    }

    fn collect(&self) -> bool {
        let mut data = self.inner.shared.lock();
        let now = now_ms(data.clock_offset);
        collect(&mut data, now);
        self.inner.shared.bump();
        true
    }

    fn snapshot(&self) -> Option<Snapshot> {
        Some(Snapshot::new(self.inner.shared.lock().clone()))
    }

    fn restore(&self, snapshot: Snapshot) -> bool {
        restore(&self.inner.shared, &snapshot);
        true
    }

    fn set_frame_bytes(&self, bytes: Option<usize>) -> bool {
        self.inner
            .shared
            .frame_bytes
            .store(bytes.unwrap_or(0), Ordering::Relaxed);
        true
    }

    fn cut_after(&self, frames: Option<u32>) -> bool {
        self.inner.shared.cut_after.store(
            frames.map_or(usize::MAX, |frames| {
                usize::try_from(frames).unwrap_or(usize::MAX)
            }),
            Ordering::Relaxed,
        );
        true
    }

    fn seed_operations(&self, repository: &str, count: u32) -> bool {
        StoreControl {
            shared: Arc::clone(&self.inner.shared),
        }
        .seed_operations(repository, count)
    }

    fn protect_bookmark(&self, repository: &str, bookmark: &str) -> bool {
        StoreControl {
            shared: Arc::clone(&self.inner.shared),
        }
        .protect_bookmark(repository, bookmark)
    }

    fn keepalive_now(&self) -> bool {
        self.inner
            .shared
            .keepalive
            .send_modify(|version| *version = version.wrapping_add(1));
        true
    }

    fn now_ms(&self) -> Option<i64> {
        let offset = self.inner.shared.lock().clock_offset;
        Some(now_ms(offset))
    }
}

/// The test hooks over a running store's shared state.
struct StoreControl {
    shared: Arc<Shared>,
}

impl Control for StoreControl {
    fn advance_clock(&self, by: Duration) -> bool {
        self.shared.advance_clock(by);
        true
    }

    fn collect(&self) -> bool {
        let mut data = self.shared.lock();
        let now = now_ms(data.clock_offset);
        collect(&mut data, now);
        self.shared.bump();
        true
    }

    fn snapshot(&self) -> Option<Snapshot> {
        Some(Snapshot::new(self.shared.lock().clone()))
    }

    fn restore(&self, snapshot: Snapshot) -> bool {
        restore(&self.shared, &snapshot);
        true
    }

    fn set_frame_bytes(&self, bytes: Option<usize>) -> bool {
        self.shared
            .frame_bytes
            .store(bytes.unwrap_or(0), Ordering::Relaxed);
        true
    }

    fn cut_after(&self, frames: Option<u32>) -> bool {
        self.shared.cut_after.store(
            frames.map_or(usize::MAX, |frames| {
                usize::try_from(frames).unwrap_or(usize::MAX)
            }),
            Ordering::Relaxed,
        );
        true
    }

    fn seed_operations(&self, repository: &str, count: u32) -> bool {
        let mut data = self.shared.lock();
        let Some(id) = data.repo_id(repository) else {
            return false;
        };
        let now = now_ms(data.clock_offset);
        let Some(repo) = data.repos.get_mut(&id) else {
            return false;
        };
        for _ in 0..count {
            repo.head_sequence += 1;
            let sequence = repo.head_sequence;
            repo.operations.push(v1::StoreOperation {
                id: hash_hex(format!("{id}:{sequence}").as_bytes()),
                repository_id: id.clone(),
                sequence,
                kind: v1::StoreOperationKind::Transition.into(),
                recorded_at: Some(ts(now)),
                description: String::new(),
                identity_id: String::new(),
                token_id: String::new(),
                agent: String::new(),
                ref_changes: Vec::new(),
                attributes: BTreeMap::new(),
            });
        }
        drop(data);
        self.shared.bump();
        true
    }

    fn protect_bookmark(&self, repository: &str, bookmark: &str) -> bool {
        let mut data = self.shared.lock();
        let Some(id) = data.repo_id(repository) else {
            return false;
        };
        let Some(repo) = data.repos.get_mut(&id) else {
            return false;
        };
        repo.protected_bookmarks.insert(bookmark.to_owned());
        true
    }

    fn keepalive_now(&self) -> bool {
        self.shared
            .keepalive
            .send_modify(|version| *version = version.wrapping_add(1));
        true
    }

    fn now_ms(&self) -> Option<i64> {
        let offset = self.shared.lock().clock_offset;
        Some(now_ms(offset))
    }
}

/// Rolls `shared`'s state back to `snapshot` and raises its epoch by one.
fn restore(shared: &Shared, snapshot: &Snapshot) {
    let Some(snapshot) = snapshot.get::<Data>() else {
        return;
    };
    let mut data = shared.lock();
    let epoch = data.epoch + 1;
    *data = snapshot.clone();
    data.epoch = epoch;
    drop(data);
    shared.bump();
}

/// The store's collector: drops unreferenced objects and partial uploads
/// past their `retained_until`, and nothing owed retention.
fn collect(data: &mut Data, now: i64) {
    for repo in data.repos.values_mut() {
        let mut reachable = HashSet::new();
        for entry in repo.refs.values() {
            if let Some(id) = parse_object_id(&entry.commit_id) {
                objects::mark_reachable(repo, id, &mut reachable);
            }
        }
        repo.objects
            .retain(|id, object| object.retained_until_ms > now || reachable.contains(id));
        repo.partials
            .retain(|_, partial| partial.retained_until_ms > now);
        // Collection removed objects; cached completions may name them.
        repo.complete
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

/// SHA-256 of `bytes`, as 64 lowercase hex digits.
pub(crate) fn hash_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    digest
        .as_ref()
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            use fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// A stable 64-bit fingerprint of `parts`, for page and resume tokens.
pub(crate) fn fingerprint(parts: &[&[u8]]) -> u64 {
    let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
    for part in parts {
        hasher.update(&(part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    let digest = hasher.finish();
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest.as_ref()[..8]);
    u64::from_be_bytes(bytes)
}

/// An opaque continuation token: a request fingerprint and an offset.
pub(crate) fn make_token(fp: u64, next: usize) -> String {
    format!("{fp:016x}{:08x}", u32::try_from(next).unwrap_or(u32::MAX))
}

/// The offset `token` holds for `fp`, when it is one this store issued.
pub(crate) fn parse_token(token: &str, fp: u64, limit: usize) -> Option<usize> {
    if token.len() != 24 || !is_lower_hex(token, 24) {
        return None;
    }
    let fp_text = token.get(..16)?;
    let next_text = token.get(16..)?;
    let token_fp = u64::from_str_radix(fp_text, 16).ok()?;
    let next = usize::from_str_radix(next_text, 16).ok()?;
    (token_fp == fp && next <= limit).then_some(next)
}

/// The store's error envelope with `code`, `kind`, `reason` and `metadata`.
pub(crate) fn failure(
    code: tonic::Code,
    kind: reef_api::v1::ErrorKind,
    reason: &str,
    message: impl Into<String>,
    metadata: BTreeMap<String, String>,
) -> tonic::Status {
    let message = message.into();
    let detail = reef_api::v1::ErrorDetail {
        kind: kind.into(),
        reason: reason.to_owned(),
        chain: vec![message.clone()],
        hint: String::new(),
        next: Vec::new(),
        metadata,
    };
    reef_api::error::status(code, message, &detail)
}

/// `REPOSITORY_NOT_FOUND`.
pub(crate) fn repository_not_found(reference: &str) -> tonic::Status {
    failure(
        tonic::Code::NotFound,
        reef_api::v1::ErrorKind::NotFound,
        reef_api::error::REPOSITORY_NOT_FOUND,
        format!("no repository {reference:?}"),
        BTreeMap::from([("repository".to_owned(), reference.to_owned())]),
    )
}

/// An `INVALID_ARGUMENT` with `reason` and `metadata`.
pub(crate) fn invalid_argument(
    reason: &str,
    message: impl Into<String>,
    metadata: BTreeMap<String, String>,
) -> tonic::Status {
    failure(
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reason,
        message,
        metadata,
    )
}

/// A `FAILED_PRECONDITION` with `reason` and `metadata`.
pub(crate) fn conflict(
    reason: &str,
    message: impl Into<String>,
    metadata: BTreeMap<String, String>,
) -> tonic::Status {
    failure(
        tonic::Code::FailedPrecondition,
        reef_api::v1::ErrorKind::Conflict,
        reason,
        message,
        metadata,
    )
}

/// The repository `reference` names, or `REPOSITORY_NOT_FOUND`.
pub(crate) fn resolved_repo(data: &Data, reference: &str) -> Result<String, tonic::Status> {
    data.repo_id(reference)
        .ok_or_else(|| repository_not_found(reference))
}

/// The requested page size: 0 means 100, more than 1,000 means 1,000.
pub(crate) fn page_size(page_size: i32) -> Result<usize, tonic::Status> {
    if page_size < 0 {
        return Err(invalid_argument(
            "",
            "page_size is negative",
            BTreeMap::new(),
        ));
    }
    Ok(match page_size {
        0 => PAGE_DEFAULT,
        n => usize::try_from(n).unwrap_or(PAGE_MAX).min(PAGE_MAX),
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use reef_evidence::session::Actor;
    use reef_evidence::sigstore::binding_payload;
    use reef_testing::sigstore::{Entry, Leaf, San, TestSigstore};

    use super::*;
    use crate::conformance::Tokens;
    use crate::conformance::fixtures;
    use crate::conformance::suite::Suite;
    use crate::memory::objects::object_state;

    const READ: &str = "reef_0000000000000001_SSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSS";
    const WRITE: &str = "reef_0000000000000002_WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW";
    const WRITE_TWO: &str = "reef_0000000000000003_XX2XX2XX2XX2XX2XX2XX2XX2XX2XX2XX2XX2XX2X";
    const ADMIN: &str = "reef_0000000000000004_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    fn tokens() -> Tokens {
        Tokens {
            read: READ.to_owned(),
            write: WRITE.to_owned(),
            write_two: WRITE_TWO.to_owned(),
            admin: ADMIN.to_owned(),
        }
    }

    fn test_builder() -> MemoryStoreBuilder {
        MemoryStore::builder()
            .token(READ, Scope::Read)
            .token(WRITE, Scope::Write)
            .token(WRITE_TWO, Scope::Write)
            .token(ADMIN, Scope::Admin)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_closes_live_subscriptions() {
        let store = test_builder().start().await.expect("store starts");
        let endpoint = store.endpoint();
        let suite = Suite::connect(&endpoint, &tokens(), Duration::from_secs(10))
            .await
            .expect("suite connects");
        let repo = suite.fresh_repo("shutdown", "").await.expect("repository");
        let mut stream = suite
            .subscribe_store_operations(
                READ,
                v1::SubscribeStoreOperationsRequest {
                    repository: repo.id,
                    ..Default::default()
                },
            )
            .await
            .expect("subscription");
        tokio::time::timeout(Duration::from_secs(5), store.shutdown())
            .await
            .expect("shutdown must not hang with a live subscription");
        let ended = tokio::time::timeout(Duration::from_secs(5), stream.message())
            .await
            .expect("the live stream must end on shutdown");
        assert!(
            matches!(ended, Ok(None) | Err(_)),
            "the live subscription did not close: {ended:?}"
        );
    }

    #[test]
    fn collector_clears_complete_cache() {
        let mut repo = Repo::default();
        let (blob_id, blob_enc) = fixtures::blob(b"child");
        let (tree_id, tree_enc) =
            fixtures::tree(vec![fixtures::file_entry("a", blob_id, false, 5)]);
        let (commit_id, commit_enc) =
            fixtures::commit(vec![ObjectId::ROOT_COMMIT], tree_id, [0x33; 16]);
        for (id, encoding, retained_until_ms) in [
            (blob_id, blob_enc, 500),
            (tree_id, tree_enc, 500),
            (commit_id, commit_enc, 1000),
        ] {
            repo.objects.insert(
                id,
                StoredObject {
                    encoding: Arc::from(encoding),
                    retained_until_ms,
                },
            );
        }
        assert_eq!(
            object_state(&repo, &commit_id),
            v1::ObjectState::Complete,
            "the commit's closure is complete before collection"
        );
        let mut data = Data {
            epoch: 1,
            next_repo: 1,
            repos: BTreeMap::from([("repo".to_owned(), repo)]),
            clock_offset: Duration::ZERO,
        };
        // At 600 the child tree and blob expire; the commit stays retained,
        // and its cached completion must be cleared.
        collect(&mut data, 600);
        let repo = &data.repos["repo"];
        assert!(repo.objects.contains_key(&commit_id));
        assert_eq!(
            object_state(repo, &commit_id),
            v1::ObjectState::Present,
            "a commit whose child the collector removed is PRESENT"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn accepts_and_refuses_sigstore_certified_attestations() {
        let kit = TestSigstore::new();
        let store = test_builder()
            .sigstore_trusted_root(kit.trusted_root())
            .start()
            .await
            .expect("store starts");
        let endpoint = store.endpoint();
        let suite = Suite::connect(&endpoint, &tokens(), Duration::from_secs(10))
            .await
            .expect("suite connects");
        let repo = suite.fresh_repo("sigstore", "").await.expect("repository");
        let signer = fixtures::key(77);
        let leaf = Leaf::new(
            "https://token.actions.githubusercontent.com",
            San::Uri(
                "https://github.com/reef-vcs/reef/.github/workflows/checks.yml@refs/heads/main"
                    .to_owned(),
            ),
        );
        let payload = binding_payload(
            signer.public_key().id(),
            Actor::Executor,
            Some("ci-7"),
            "ses_0123456789abcdef",
        );
        let bundle = kit.keyless_bundle(
            signer.public_key().spki(),
            &|message| signer.sign_bytes(message),
            &payload,
            &leaf,
            Entry::default(),
        );
        let (_, mut att) = fixtures::evidence_attestation(
            &signer,
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            "sigstore",
        );
        att.certificate = bundle.into_bytes();
        att.issuer_public_key = Vec::new();
        let stored = suite
            .put_attestations(
                ADMIN,
                v1::PutAttestationsRequest {
                    repository: repo.id.clone(),
                    attestations: vec![att.clone()],
                    change_ids: Vec::new(),
                },
            )
            .await
            .expect("the store accepts a Sigstore-certified attestation");
        assert_eq!(stored.stored.len(), 1);
        assert_eq!(
            stored.stored[0]
                .attestation
                .as_ref()
                .map(|stored| stored.certificate.clone()),
            Some(att.certificate.clone())
        );

        // A bundle that does not parse is refused with why certificate.
        let mut bad = att.clone();
        bad.certificate = b"not a Sigstore bundle".to_vec();
        let status = suite
            .put_attestations(
                ADMIN,
                v1::PutAttestationsRequest {
                    repository: repo.id.clone(),
                    attestations: vec![bad],
                    change_ids: Vec::new(),
                },
            )
            .await
            .expect_err("a malformed bundle is refused");
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        let detail = reef_api::error::detail(&status).expect("ErrorDetail");
        assert_eq!(detail.reason, reef_api::error::ATTESTATION_INVALID);
        assert_eq!(
            detail.metadata.get("why").map(String::as_str),
            Some("certificate")
        );

        // A valid bundle whose certified key differs from the attestation's
        // public_key is refused: the certificate binds another key.
        let other_signer = fixtures::key(78);
        let other_payload = binding_payload(
            other_signer.public_key().id(),
            Actor::Executor,
            Some("ci-7"),
            "ses_0123456789abcdef",
        );
        let other_bundle = kit.keyless_bundle(
            other_signer.public_key().spki(),
            &|message| other_signer.sign_bytes(message),
            &other_payload,
            &leaf,
            Entry::default(),
        );
        let mut mismatched = att.clone();
        mismatched.certificate = other_bundle.into_bytes();
        let status = suite
            .put_attestations(
                ADMIN,
                v1::PutAttestationsRequest {
                    repository: repo.id.clone(),
                    attestations: vec![mismatched],
                    change_ids: Vec::new(),
                },
            )
            .await
            .expect_err("a bundle certifying another key is refused");
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        let detail = reef_api::error::detail(&status).expect("ErrorDetail");
        assert_eq!(detail.reason, reef_api::error::ATTESTATION_INVALID);
        assert_eq!(
            detail.metadata.get("why").map(String::as_str),
            Some("certificate")
        );

        // A valid bundle from a Sigstore the store does not trust is refused.
        let foreign_kit = TestSigstore::new();
        let foreign = foreign_kit.keyless_bundle(
            signer.public_key().spki(),
            &|message| signer.sign_bytes(message),
            &payload,
            &leaf,
            Entry::default(),
        );
        let mut foreign_att = att;
        foreign_att.certificate = foreign.into_bytes();
        let status = suite
            .put_attestations(
                ADMIN,
                v1::PutAttestationsRequest {
                    repository: repo.id,
                    attestations: vec![foreign_att],
                    change_ids: Vec::new(),
                },
            )
            .await
            .expect_err("a bundle from an untrusted Sigstore is refused");
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        let detail = reef_api::error::detail(&status).expect("ErrorDetail");
        assert_eq!(detail.reason, reef_api::error::ATTESTATION_INVALID);
        assert_eq!(
            detail.metadata.get("why").map(String::as_str),
            Some("certificate")
        );
        store.shutdown().await;
    }
}
