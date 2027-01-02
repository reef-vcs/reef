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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use reef_api::store::auth::{
    AuthError, AuthLayer, Authenticator, Authorizer, Caller, Scope, ScopeAuthorizer, TokenState,
};
use reef_api::store::v1;
use reef_evidence::SigningKey;
use reef_evidence::sigstore::TrustedRoot;
use reef_objects::ObjectId;
use reef_store_core::attest::CheckedWitness;
use reef_store_core::grpc::NotImplementedLayer;
use reef_store_core::limits::{MAX_BATCH_BYTES, MAX_BATCH_ENTRIES};
use reef_store_core::log::op_chain;
use reef_store_core::names::{RefKey, hex_of};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tonic::transport::Server;
use tonic::transport::server::Connected;

use crate::conformance::{Control, Endpoint, Snapshot};
use crate::memory::faults::{Fault, FaultLayer, Faults};
use crate::memory::handlers::Store;
pub(crate) use crate::memory::objects::{now_ms, ts};

mod access;
mod attest;
mod faults;
mod fetch;
mod handlers;
mod log;
mod objects;
mod refs;

/// Why `MemoryStore` could not start.
#[derive(Debug)]
pub struct StoreError(String);

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StoreError {}

/// One ref the store holds.
#[derive(Clone)]
pub(crate) struct RefEntry {
    pub(crate) commit_id: String,
    pub(crate) visibility: v1::Visibility,
    pub(crate) owner_token_id: String,
    pub(crate) owner_identity_id: String,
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
    pub(crate) witnesses: Vec<CheckedWitness>,
    pub(crate) change_ids: Vec<String>,
    pub(crate) subject_key: String,
    pub(crate) subject_hex: String,
    pub(crate) predicate_type: String,
    /// The attestation chain at this row's sequence.
    pub(crate) chain: [u8; 32],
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
    /// The log's chain at the head operation.
    pub(crate) chain: [u8; 32],
    /// The attestation chain at `attestation_sequence`.
    pub(crate) att_chain: [u8; 32],
    pub(crate) refs: BTreeMap<RefKey, RefEntry>,
    pub(crate) objects: HashMap<ObjectId, StoredObject>,
    /// Objects `Control::corrupt_object` says fetches cannot read.
    pub(crate) corrupt: HashSet<ObjectId>,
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
            chain: self.chain,
            att_chain: self.att_chain,
            refs: self.refs.clone(),
            objects: self.objects.clone(),
            corrupt: self.corrupt.clone(),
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
    /// Who may call what, asked at the layer and again by each handler.
    pub(crate) authorizer: Arc<dyn Authorizer>,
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
    /// `MemoryStoreBuilder::unreferenced_object_quota`, off by default.
    pub(crate) unreferenced_object_quota: Option<usize>,
    /// `MemoryStoreBuilder::max_batch_entries`.
    pub(crate) max_batch_entries: usize,
    /// `MemoryStoreBuilder::max_batch_bytes`.
    pub(crate) max_batch_bytes: usize,
    /// `MemoryStore::ignore_change_id_lists`.
    pub(crate) ignores_change_id_lists: AtomicBool,
    /// The faults armed on unary calls.
    pub(crate) faults: Arc<Mutex<Faults>>,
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

    /// Runs the `nth` unary call from now (1 is the next) and answers
    /// `UNAVAILABLE`, `retry_after_ms` 1,000, in place of its answer.
    pub fn lose_answer(&self, nth: usize) {
        self.arm(nth, Fault::LoseAnswer);
    }

    /// Answers `UNAVAILABLE` to the `nth` unary call from now (1 is the
    /// next) without running it.
    pub fn refuse_call(&self, nth: usize) {
        self.arm(nth, Fault::Refuse);
    }

    /// Never answers the `nth` unary call from now (1 is the next), running
    /// it first when `run` is set. The receiver hears when the store has got
    /// that far, so that a test can end the client there.
    pub fn stall_call(&self, nth: usize, run: bool) -> oneshot::Receiver<()> {
        let (reached, stalled) = oneshot::channel();
        self.arm(nth, Fault::Stall { run, reached });
        stalled
    }

    /// Holds the `nth` unary call from now (1 is the next) before it runs.
    /// The receiver hears when the store has got it, and it runs once the
    /// sender is used or dropped: what a test does in between happens first.
    pub fn hold_call(&self, nth: usize) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached, held) = oneshot::channel();
        let (go, release) = oneshot::channel();
        self.arm(nth, Fault::Hold { reached, release });
        (held, go)
    }

    /// Whether puts ignore `attestation_change_ids` from now on, as a store before
    /// revision 4 does.
    pub fn ignore_change_id_lists(&self, ignore: bool) {
        self.inner
            .shared
            .ignores_change_id_lists
            .store(ignore, Ordering::Relaxed);
    }

    /// Whether every call of `method`, as [`MemoryStore::calls`] names it, is refused as
    /// `UNAVAILABLE` from now on.
    pub fn set_down(&self, method: &str, down: bool) {
        let mut faults = self
            .inner
            .shared
            .faults
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if down {
            faults.down.insert(method.to_owned());
        } else {
            faults.down.remove(method);
        }
    }

    /// Rejects the `nth` call of `method` from now with `INVALID_ARGUMENT`; 1 is the next.
    pub fn reject_call(&self, method: &str, nth: usize) {
        self.inner
            .shared
            .faults
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .reject
            .insert(method.to_owned(), nth);
    }

    /// The method of every unary call so far, in the order they arrived.
    pub fn calls(&self) -> Vec<String> {
        self.inner
            .shared
            .faults
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .calls
            .clone()
    }

    fn arm(&self, nth: usize, fault: Fault) {
        self.inner
            .shared
            .faults
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .arm(nth, fault);
    }

    /// Rolls the store back to `snapshot` and keeps its epoch: a store gone
    /// back without saying so, which a client must see for itself.
    pub fn simulate_rollback(&self, snapshot: &Snapshot) {
        if let Some(snapshot) = snapshot.get::<Data>() {
            let mut data = self.inner.shared.lock();
            let epoch = data.epoch;
            *data = snapshot.clone();
            data.epoch = epoch;
            drop(data);
            self.inner.shared.bump();
        }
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
    max_batch_entries: Option<usize>,
    max_batch_bytes: Option<usize>,
    authorizer: Option<Arc<dyn Authorizer>>,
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

    /// Advertises `n` as `max_batch_entries` and refuses a `PutObjects` of
    /// more (default: the protocol's 4,096).
    #[must_use]
    pub fn max_batch_entries(mut self, n: usize) -> Self {
        self.max_batch_entries = Some(n);
        self
    }

    /// Advertises `n` as `max_batch_bytes`, which the client keeps to (default: the
    /// protocol's 3 MiB).
    #[must_use]
    pub fn max_batch_bytes(mut self, n: usize) -> Self {
        self.max_batch_bytes = Some(n);
        self
    }

    /// Who may call what (default: `ScopeAuthorizer`).
    #[must_use]
    pub fn authorizer(mut self, authorizer: Arc<dyn Authorizer>) -> Self {
        self.authorizer = Some(authorizer);
        self
    }

    /// Starts the store on a loopback port.
    pub async fn start(self) -> Result<MemoryStore, StoreError> {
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
        let authorizer = self.authorizer.unwrap_or_else(|| Arc::new(ScopeAuthorizer));
        let shared = Arc::new(Shared {
            authorizer: Arc::clone(&authorizer),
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
            unreferenced_object_quota: self.unreferenced_object_quota,
            max_batch_entries: self.max_batch_entries.unwrap_or(MAX_BATCH_ENTRIES),
            max_batch_bytes: self.max_batch_bytes.unwrap_or(MAX_BATCH_BYTES),
            ignores_change_id_lists: AtomicBool::new(false),
            faults: Arc::default(),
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
        let auth = AuthLayer::new(Arc::new(TokenAuthenticator { tokens }), authorizer);
        let handler = Store {
            shared: Arc::clone(&shared),
        };
        let object_service = v1::object_service_server::ObjectServiceServer::new(handler.clone())
            .accept_compressed(tonic::codec::CompressionEncoding::Zstd)
            .send_compressed(tonic::codec::CompressionEncoding::Zstd);
        let router = Server::builder()
            .layer(auth)
            .layer(FaultLayer(Arc::clone(&shared.faults)))
            .layer(NotImplementedLayer)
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

    fn corrupt_object(&self, repository: &str, id: ObjectId) -> bool {
        StoreControl {
            shared: Arc::clone(&self.inner.shared),
        }
        .corrupt_object(repository, id)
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

    fn corrupt_object(&self, repository: &str, id: ObjectId) -> bool {
        let mut data = self.shared.lock();
        let Some(repo) = data.repo_id(repository) else {
            return false;
        };
        data.repos
            .get_mut(&repo)
            .is_some_and(|repo| repo.corrupt.insert(id))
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
            let mut operation = v1::StoreOperation {
                id: String::new(),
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
            };
            let chain = op_chain(&repo.chain, &operation);
            operation.id = hex_of(&chain);
            repo.chain = chain;
            repo.operations.push(operation);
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
        let reachable = objects::reached_by_refs(repo);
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use reef_evidence::session::Actor;
    use reef_evidence::sigstore::binding_payload;
    use reef_testing::sigstore::{Entry, Leaf, San, TestSigstore};

    use prost_reflect::{
        DescriptorPool, DynamicMessage, FieldDescriptor, MessageDescriptor, Value,
    };
    use reef_api::store::auth::Resource;
    use reef_store_core::errors::repository_not_found;
    use tonic::transport::Channel;

    use super::*;
    use crate::conformance::Tokens;
    use crate::conformance::fixtures;
    use crate::conformance::repository::invoke;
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
                    attestation_change_ids: Vec::new(),
                    repository: repo.id.clone(),
                    attestations: vec![att.clone()],
                    change_ids: Vec::new(),
                },
            )
            .await
            .expect("the store accepts a Sigstore-certified attestation");
        assert_eq!(stored.stored.len(), 1);
        let listed = suite
            .list_attestations(
                ADMIN,
                v1::ListAttestationsRequest {
                    repository: repo.id.clone(),
                    ..Default::default()
                },
            )
            .await
            .expect("listed");
        assert_eq!(
            listed.attestations[0]
                .attestation
                .as_ref()
                .map(|stored| stored.certificate.clone()),
            Some(att.certificate.clone())
        );

        // The same bundle spelled otherwise is the same certificate: the
        // bytes first sent stay, and the chain with them.
        let held = || {
            let data = store.inner.shared.lock();
            let held = &data.repos[&repo.id];
            (held.att_chain, held.attestation_sequence)
        };
        let before = held();
        let mut spelled = att.clone();
        spelled.certificate.insert(0, b' ');
        for again in [spelled, att.clone()] {
            suite
                .put_attestations(
                    ADMIN,
                    v1::PutAttestationsRequest {
                        attestation_change_ids: Vec::new(),
                        repository: repo.id.clone(),
                        attestations: vec![again],
                        change_ids: Vec::new(),
                    },
                )
                .await
                .expect("the same bundle again");
        }
        assert_eq!(held(), before);

        // A bundle that does not parse is refused with why certificate.
        let mut bad = att.clone();
        bad.certificate = b"not a Sigstore bundle".to_vec();
        let status = suite
            .put_attestations(
                ADMIN,
                v1::PutAttestationsRequest {
                    attestation_change_ids: Vec::new(),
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
                    attestation_change_ids: Vec::new(),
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
                    attestation_change_ids: Vec::new(),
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

    /// Refuses one repository with `answer`, allows everything else, and
    /// records every question.
    #[derive(Default)]
    struct RefusesOne {
        refused: Mutex<String>,
        answer: Mutex<Option<AuthError>>,
        asked: Mutex<Vec<(String, String)>>,
    }

    impl Authorizer for RefusesOne {
        fn allow(
            &self,
            _caller: &Caller,
            resource: Resource<'_>,
            _access: reef_api::v1::Access,
            method: &str,
        ) -> Result<(), AuthError> {
            self.asked
                .lock()
                .unwrap()
                .push((method.to_owned(), format!("{resource:?}")));
            match &*self.answer.lock().unwrap() {
                Some(answer) if resource == Resource::Repository(&self.refused.lock().unwrap()) => {
                    Err(answer.clone())
                }
                _ => Ok(()),
            }
        }
    }

    /// The calls that name no repository. Every other one names one, and a new
    /// call is in neither list until it is added here.
    const ON_THE_STORE: [&str; 2] = [
        "/reef.store.v1.RepositoryService/CreateRepository",
        "/reef.store.v1.RepositoryService/GetStoreInfo",
    ];
    const ON_A_REPOSITORY: [&str; 12] = [
        "/reef.store.v1.AttestationService/ListAttestations",
        "/reef.store.v1.AttestationService/PutAttestations",
        "/reef.store.v1.LogService/ListStoreOperations",
        "/reef.store.v1.LogService/SubscribeStoreOperations",
        "/reef.store.v1.ObjectService/CheckObjects",
        "/reef.store.v1.ObjectService/ConfirmObjects",
        "/reef.store.v1.ObjectService/FetchCommits",
        "/reef.store.v1.ObjectService/FetchObjects",
        "/reef.store.v1.ObjectService/PutObjects",
        "/reef.store.v1.RefService/ListRefs",
        "/reef.store.v1.RefService/UpdateRefs",
        "/reef.store.v1.RepositoryService/GetRepository",
    ];

    fn same(path: &str, got: Result<(), tonic::Status>, wanted: &tonic::Status) {
        let got = got.expect_err(path);
        assert_eq!(
            (got.code(), got.message(), got.details()),
            (wanted.code(), wanted.message(), wanted.details()),
            "{path}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_call_asks_about_the_repository_it_names() {
        let mut served: Vec<&str> = ON_THE_STORE.into_iter().chain(ON_A_REPOSITORY).collect();
        served.sort_unstable();
        assert_eq!(served, reef_api::store_methods().collect::<Vec<_>>());

        let authorizer = Arc::new(RefusesOne::default());
        let store = test_builder()
            .authorizer(authorizer.clone())
            .start()
            .await
            .expect("store starts");
        let suite = Suite::connect(&store.endpoint(), &tokens(), Duration::from_secs(10))
            .await
            .expect("suite connects");
        let kept = suite.fresh_repo("kept", "").await.expect("repository");
        let refused = suite.fresh_repo("refused", "").await.expect("repository");
        refused
            .id
            .clone_into(&mut authorizer.refused.lock().unwrap());
        let denied = AuthError::NoRole {
            repository: Some(refused.id.clone()),
            needed: reef_api::store::auth::Role::Read,
        };

        for answer in [AuthError::Hidden, denied] {
            *authorizer.answer.lock().unwrap() = Some(answer.clone());
            // A hidden repository answers as one that does not exist.
            let wanted = match &answer {
                AuthError::Hidden => repository_not_found(&refused.id),
                other => other.status(),
            };
            for path in ON_A_REPOSITORY {
                authorizer.asked.lock().unwrap().clear();
                same(path, invoke(&suite, ADMIN, &refused, path).await, &wanted);
                let asked = authorizer.asked.lock().unwrap().clone();
                let resource = |resource: Resource<'_>| (path.to_owned(), format!("{resource:?}"));
                assert_eq!(
                    asked,
                    [
                        resource(Resource::Unread),
                        resource(Resource::Repository(&refused.id))
                    ],
                    "{path}"
                );
                invoke(&suite, ADMIN, &kept, path).await.expect(path);
            }
            for path in ON_THE_STORE {
                authorizer.asked.lock().unwrap().clear();
                invoke(&suite, ADMIN, &refused, path).await.expect(path);
                let asked = authorizer.asked.lock().unwrap().clone();
                assert_eq!(
                    asked[1],
                    (path.to_owned(), format!("{:?}", Resource::Store)),
                    "{path}"
                );
            }
            // Its name, to whoever may create repositories.
            let wanted = match &answer {
                AuthError::Hidden => reef_store_core::repository::name_taken(&refused.name),
                other => other.status(),
            };
            let got = suite.create_repository(ADMIN, &refused.name, 1, "").await;
            same("CreateRepository", got.map(|_| ()), &wanted);
            let got = suite.create_repository(ADMIN, &refused.name, 2, "").await;
            same("CreateRepository, format 2", got.map(|_| ()), &wanted);
        }
        store.shutdown().await;
    }

    /// Every path through `message` that ends at a string or bytes field.
    fn text_fields(message: &MessageDescriptor) -> Vec<Vec<FieldDescriptor>> {
        message
            .fields()
            .flat_map(|field| match field.kind() {
                prost_reflect::Kind::String | prost_reflect::Kind::Bytes => vec![vec![field]],
                prost_reflect::Kind::Message(inner) => text_fields(&inner)
                    .into_iter()
                    .map(|mut path| {
                        path.insert(0, field.clone());
                        path
                    })
                    .collect(),
                _ => Vec::new(),
            })
            .collect()
    }

    /// A `message` that holds `leaf` at the end of `path` and nothing else.
    fn holding(
        message: MessageDescriptor,
        path: &[FieldDescriptor],
        leaf: Value,
    ) -> DynamicMessage {
        let field = &path[0];
        let value = match field.kind() {
            prost_reflect::Kind::Message(inner) if path.len() > 1 => {
                Value::Message(holding(inner, &path[1..], leaf))
            }
            _ => leaf,
        };
        let mut message = DynamicMessage::new(message);
        let value = if field.is_list() {
            Value::List(vec![value])
        } else {
            value
        };
        message.set_field(field, value);
        message
    }

    /// The size of what `path` answers `message`: nothing for a success.
    async fn answer_size(channel: Channel, path: &'static str, message: DynamicMessage) -> usize {
        let mut client = tonic::client::Grpc::new(channel);
        client.ready().await.expect("connected");
        let mut request = tonic::Request::new(message);
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {ADMIN}").parse().unwrap());
        let codec = tonic_prost::ProstCodec::<DynamicMessage, ()>::default();
        // Every method answers as a stream would: an error at once, or with
        // its first message.
        let answered = client
            .server_streaming(request, path.parse().unwrap(), codec)
            .await;
        let failed = match answered {
            Ok(response) => {
                let mut stream = response.into_inner();
                tokio::time::timeout(Duration::from_secs(1), stream.message())
                    .await
                    .unwrap_or(Ok(None))
                    .err()
            }
            Err(status) => Some(status),
        };
        failed.map_or(0, |status| {
            // An answer too large for the client to take reaches it as an
            // error of its own, with no detail of the store's.
            assert!(
                !status.details().is_empty(),
                "{path} was not answered: {:?}: {}",
                status.code(),
                status.message()
            );
            status.message().len() + status.details().len()
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_answer_repeats_more_than_a_short_piece_of_a_request() {
        let store = test_builder().start().await.expect("store starts");
        let suite = Suite::connect(&store.endpoint(), &tokens(), Duration::from_secs(30))
            .await
            .expect("suite connects");
        let repo = suite.fresh_repo("oversized", "").await.expect("repository");
        let pool = DescriptorPool::decode(reef_api::STORE_FILE_DESCRIPTOR_SET).unwrap();
        // Control characters, which an escaping error would grow most.
        let huge = "\u{1}".repeat(4_000_000);
        let mut fields = 0;
        for path in reef_api::store_methods() {
            let (service, method) = path[1..].split_once('/').unwrap();
            let input = pool
                .get_service_by_name(service)
                .and_then(|service| service.methods().find(|found| found.name() == method))
                .expect(path)
                .input();
            for field_path in text_fields(&input) {
                let leaf = if field_path.last().unwrap().kind() == prost_reflect::Kind::String {
                    Value::String(huge.clone())
                } else {
                    Value::Bytes(huge.clone().into())
                };
                let mut message = holding(input.clone(), &field_path, leaf);
                if field_path[0].name() != "repository"
                    && input.get_field_by_name("repository").is_some()
                {
                    message.set_field_by_name("repository", Value::String(repo.id.clone()));
                }
                let named: Vec<&str> = field_path.iter().map(FieldDescriptor::name).collect();
                let size = answer_size(suite.channel(), path, message).await;
                assert!(size < 4096, "{path} {named:?} answered {size} bytes");
                fields += 1;
            }
        }
        assert!(fields > 25, "{fields}");

        // A library's own words for an envelope can quote it.
        let envelope = format!(
            r#"{{"payloadType":"{}","payload":"","signatures":[{{"keyid":"k","sig":""}}]}}"#,
            "x".repeat(60_000)
        );
        let refused = suite
            .put_attestations(
                ADMIN,
                v1::PutAttestationsRequest {
                    repository: repo.id.clone(),
                    attestations: vec![v1::Attestation {
                        envelope: envelope.into_bytes(),
                        ..Default::default()
                    }],
                    change_ids: Vec::new(),
                    attestation_change_ids: Vec::new(),
                },
            )
            .await
            .expect_err("no such payload type");
        let size = refused.message().len() + refused.details().len();
        assert!(size < 4096, "{}: {size}", refused.message().len());
        store.shutdown().await;
    }
}
