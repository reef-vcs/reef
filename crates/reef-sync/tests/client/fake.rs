//! A store that answers whatever a test tells it to, over TLS on loopback.

use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use http_body_util::BodyExt as _;
use reef_api::store::v1;
use reef_api::store::v1::attestation_service_server::{
    AttestationService, AttestationServiceServer,
};
use reef_api::store::v1::log_service_server::{LogService, LogServiceServer};
use reef_api::store::v1::object_service_server::{ObjectService, ObjectServiceServer};
use reef_api::store::v1::ref_service_server::{RefService, RefServiceServer};
use reef_api::store::v1::repository_service_server::{RepositoryService, RepositoryServiceServer};
use reef_store_core::limits;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tonic::body::Body;
use tonic::codegen::tokio_stream::wrappers::TcpListenerStream;
use tonic::codegen::tokio_stream::{self, StreamExt as _};
use tonic::codegen::{BoxStream, Service, http};
use tonic::transport::Server;
use tonic::transport::server::Connected;
use tonic::{Request, Response, Status};

pub(crate) const REPOSITORY: &str = "00000000000000aa";

/// An answer, given after `delay`.
pub(crate) struct Reply<T> {
    pub(crate) delay: Duration,
    pub(crate) answer: Result<T, Status>,
}

pub(crate) fn ok<T>(answer: T) -> Reply<T> {
    Reply {
        delay: Duration::ZERO,
        answer: Ok(answer),
    }
}

pub(crate) fn fail<T>(status: Status) -> Reply<T> {
    Reply {
        delay: Duration::ZERO,
        answer: Err(status),
    }
}

pub(crate) type On<Req, Res> = Box<dyn Fn(Req) -> Reply<Res> + Send + Sync>;

fn unscripted<Req: 'static, Res: 'static>() -> On<Req, Res> {
    Box::new(|_| fail(Status::unimplemented("not scripted")))
}

/// The protocol's own limits, as an honest store advertises them.
pub(crate) fn store_info() -> v1::GetStoreInfoResponse {
    let limit = |n: usize| u32::try_from(n).expect("a limit");
    v1::GetStoreInfoResponse {
        object_formats: vec![1],
        max_object_bytes: limit(limits::MAX_OBJECT),
        max_batch_bytes: limit(limits::MAX_BATCH_BYTES),
        max_check_ids: limit(limits::MAX_CHECK_IDS),
        max_part_bytes: limit(limits::MAX_PART),
        max_batch_entries: limit(limits::MAX_BATCH_ENTRIES),
        epoch: 1,
        ..v1::GetStoreInfoResponse::default()
    }
}

pub(crate) fn repository(head_sequence: u64) -> v1::GetRepositoryResponse {
    v1::GetRepositoryResponse {
        repository: Some(v1::Repository {
            id: REPOSITORY.to_owned(),
            name: "sync".to_owned(),
            object_format: 1,
            head_sequence,
            epoch: 1,
            ..v1::Repository::default()
        }),
    }
}

/// What the fake answers. A test replaces the answers it is about.
pub(crate) struct Script {
    pub(crate) store_info: On<v1::GetStoreInfoRequest, v1::GetStoreInfoResponse>,
    pub(crate) create_repository: On<v1::CreateRepositoryRequest, v1::CreateRepositoryResponse>,
    pub(crate) get_repository: On<v1::GetRepositoryRequest, v1::GetRepositoryResponse>,
    pub(crate) check_objects: On<v1::CheckObjectsRequest, v1::CheckObjectsResponse>,
    pub(crate) confirm_objects: On<v1::ConfirmObjectsRequest, v1::ConfirmObjectsResponse>,
    pub(crate) put_objects: On<v1::PutObjectsRequest, v1::PutObjectsResponse>,
    pub(crate) list_refs: On<v1::ListRefsRequest, v1::ListRefsResponse>,
    pub(crate) update_refs: On<v1::UpdateRefsRequest, v1::UpdateRefsResponse>,
    pub(crate) list_store_operations:
        On<v1::ListStoreOperationsRequest, v1::ListStoreOperationsResponse>,
    /// The frames of a subscription, which then stays open and silent.
    pub(crate) subscribe:
        On<v1::SubscribeStoreOperationsRequest, Vec<v1::SubscribeStoreOperationsResponse>>,
    pub(crate) put_attestations: On<v1::PutAttestationsRequest, v1::PutAttestationsResponse>,
    pub(crate) list_attestations: On<v1::ListAttestationsRequest, v1::ListAttestationsResponse>,
    /// A subscription ends after its frames, instead of staying open.
    pub(crate) subscribe_ends: bool,
    /// Answers of the method whose path ends like this carry a
    /// `grpc-status-details-bin` that is not base64, in the headers when
    /// they hold the status and in the trailers.
    pub(crate) poisoned: Option<&'static str>,
}

impl Default for Script {
    fn default() -> Script {
        Script {
            store_info: Box::new(|_| ok(store_info())),
            create_repository: unscripted(),
            get_repository: Box::new(|_| ok(repository(1))),
            check_objects: unscripted(),
            confirm_objects: unscripted(),
            put_objects: unscripted(),
            list_refs: unscripted(),
            update_refs: unscripted(),
            list_store_operations: unscripted(),
            subscribe: unscripted(),
            put_attestations: unscripted(),
            list_attestations: unscripted(),
            subscribe_ends: false,
            poisoned: None,
        }
    }
}

/// What the fake has seen.
#[derive(Default)]
pub(crate) struct Seen {
    pub(crate) connections: AtomicUsize,
    /// Every request's `authorization`.
    pub(crate) tokens: Mutex<Vec<String>>,
}

#[derive(Clone)]
struct Answering {
    script: Arc<Script>,
    seen: Arc<Seen>,
}

impl Answering {
    async fn answer<Req, Res>(
        &self,
        request: Request<Req>,
        on: &On<Req, Res>,
    ) -> Result<Res, Status> {
        if let Some(token) = request.metadata().get("authorization") {
            self.seen
                .tokens
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(token.to_str().unwrap_or_default().to_owned());
        }
        let reply = on(request.into_inner());
        tokio::time::sleep(reply.delay).await;
        reply.answer
    }
}

macro_rules! unary {
    ($name:ident, $script:ident, $request:ty, $response:ty) => {
        fn $name<'a, 'f>(
            &'a self,
            request: Request<$request>,
        ) -> Pin<Box<dyn Future<Output = Result<Response<$response>, Status>> + Send + 'f>>
        where
            'a: 'f,
            Self: 'f,
        {
            Box::pin(async move {
                self.answer(request, &self.script.$script)
                    .await
                    .map(Response::new)
            })
        }
    };
}

impl RepositoryService for Answering {
    unary!(
        get_store_info,
        store_info,
        v1::GetStoreInfoRequest,
        v1::GetStoreInfoResponse
    );
    unary!(
        create_repository,
        create_repository,
        v1::CreateRepositoryRequest,
        v1::CreateRepositoryResponse
    );
    unary!(
        get_repository,
        get_repository,
        v1::GetRepositoryRequest,
        v1::GetRepositoryResponse
    );
}

impl ObjectService for Answering {
    unary!(
        check_objects,
        check_objects,
        v1::CheckObjectsRequest,
        v1::CheckObjectsResponse
    );
    unary!(
        confirm_objects,
        confirm_objects,
        v1::ConfirmObjectsRequest,
        v1::ConfirmObjectsResponse
    );
    unary!(
        put_objects,
        put_objects,
        v1::PutObjectsRequest,
        v1::PutObjectsResponse
    );

    type FetchObjectsStream = BoxStream<v1::FetchObjectsResponse>;
    type FetchCommitsStream = BoxStream<v1::FetchCommitsResponse>;

    fn fetch_objects<'a, 'f>(
        &'a self,
        _: Request<v1::FetchObjectsRequest>,
    ) -> Pin<Box<dyn Future<Output = Result<Response<Self::FetchObjectsStream>, Status>> + Send + 'f>>
    where
        'a: 'f,
        Self: 'f,
    {
        Box::pin(async { Err(Status::unimplemented("not scripted")) })
    }

    fn fetch_commits<'a, 'f>(
        &'a self,
        _: Request<v1::FetchCommitsRequest>,
    ) -> Pin<Box<dyn Future<Output = Result<Response<Self::FetchCommitsStream>, Status>> + Send + 'f>>
    where
        'a: 'f,
        Self: 'f,
    {
        Box::pin(async { Err(Status::unimplemented("not scripted")) })
    }
}

impl RefService for Answering {
    unary!(
        list_refs,
        list_refs,
        v1::ListRefsRequest,
        v1::ListRefsResponse
    );
    unary!(
        update_refs,
        update_refs,
        v1::UpdateRefsRequest,
        v1::UpdateRefsResponse
    );
}

impl LogService for Answering {
    unary!(
        list_store_operations,
        list_store_operations,
        v1::ListStoreOperationsRequest,
        v1::ListStoreOperationsResponse
    );

    type SubscribeStoreOperationsStream = BoxStream<v1::SubscribeStoreOperationsResponse>;

    fn subscribe_store_operations<'a, 'f>(
        &'a self,
        request: Request<v1::SubscribeStoreOperationsRequest>,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Response<Self::SubscribeStoreOperationsStream>, Status>>
                + Send
                + 'f,
        >,
    >
    where
        'a: 'f,
        Self: 'f,
    {
        Box::pin(async move {
            let frames = self.answer(request, &self.script.subscribe).await?;
            let sent = tokio_stream::iter(frames.into_iter().map(Ok));
            let stream: Self::SubscribeStoreOperationsStream = if self.script.subscribe_ends {
                Box::pin(sent)
            } else {
                Box::pin(sent.chain(tokio_stream::pending()))
            };
            Ok(Response::new(stream))
        })
    }
}

impl AttestationService for Answering {
    unary!(
        put_attestations,
        put_attestations,
        v1::PutAttestationsRequest,
        v1::PutAttestationsResponse
    );
    unary!(
        list_attestations,
        list_attestations,
        v1::ListAttestationsRequest,
        v1::ListAttestationsResponse
    );
}

fn poison(headers: &mut http::HeaderMap) {
    headers.insert(
        "grpc-status-details-bin",
        http::HeaderValue::from_static("!not base64!"),
    );
}

#[derive(Clone)]
struct Poisoned<S> {
    inner: S,
    path: Option<&'static str>,
}

impl<S> Service<http::Request<Body>> for Poisoned<S>
where
    S: Service<http::Request<Body>, Response = http::Response<Body>>,
    S::Future: Send + 'static,
    S::Error: 'static,
{
    type Response = http::Response<Body>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        let poisoned = self
            .path
            .is_some_and(|path| request.uri().path().ends_with(path));
        let answer = self.inner.call(request);
        Box::pin(async move {
            let mut response = answer.await?;
            if !poisoned {
                return Ok(response);
            }
            if response.headers().contains_key("grpc-status") {
                poison(response.headers_mut());
            }
            Ok(response.map(|body| {
                Body::new(body.map_frame(|mut frame| {
                    if let Some(trailers) = frame.trailers_mut() {
                        poison(trailers);
                    }
                    frame
                }))
            }))
        })
    }
}

struct Tls(tokio_rustls::server::TlsStream<TcpStream>);

impl Connected for Tls {
    type ConnectInfo = ();

    fn connect_info(&self) {}
}

impl AsyncRead for Tls {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for Tls {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

pub(crate) struct Fake {
    pub(crate) url: String,
    pub(crate) pin: String,
    pub(crate) seen: Arc<Seen>,
}

impl Fake {
    pub(crate) async fn start(script: Script) -> Fake {
        let key = rcgen::KeyPair::generate().expect("a key");
        let certificate = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()])
            .expect("parameters")
            .self_signed(&key)
            .expect("a certificate");
        let pin = reef_client::remote::fingerprint(certificate.der()).expect("a fingerprint");
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
            )
            .expect("a server config");
        tls.alpn_protocols = vec![b"h2".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bound");
        let url = format!("https://{}", listener.local_addr().expect("an address"));
        let seen = Arc::new(Seen::default());
        let path = script.poisoned;
        let service = Answering {
            script: Arc::new(script),
            seen: Arc::clone(&seen),
        };
        let accepted = Arc::clone(&seen);
        let incoming = TcpListenerStream::new(listener).then(move |stream| {
            accepted.connections.fetch_add(1, Ordering::SeqCst);
            let acceptor = acceptor.clone();
            async move { acceptor.accept(stream?).await.map(Tls) }
        });
        tokio::spawn(
            Server::builder()
                .layer(tower::layer::layer_fn(move |inner| Poisoned {
                    inner,
                    path,
                }))
                .add_service(RepositoryServiceServer::new(service.clone()))
                .add_service(ObjectServiceServer::new(service.clone()))
                .add_service(RefServiceServer::new(service.clone()))
                .add_service(LogServiceServer::new(service.clone()))
                .add_service(AttestationServiceServer::new(service))
                .serve_with_incoming(incoming),
        );
        Fake { url, pin, seen }
    }
}
