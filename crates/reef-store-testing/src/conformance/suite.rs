//! The suite's TLS client, RPC helpers and small assertions.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reef_api::store::v1;
use reef_api::store::v1::{
    attestation_service_client::AttestationServiceClient, log_service_client::LogServiceClient,
    object_service_client::ObjectServiceClient, ref_service_client::RefServiceClient,
    repository_service_client::RepositoryServiceClient,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tokio::net::TcpStream;
use tonic::codegen::Service;
use tonic::codegen::http;
use tonic::transport::{Channel, Endpoint as TonicEndpoint};
use tonic::{Status, Streaming};

use crate::conformance::{Control, Endpoint, Tokens};

/// A token the store does not know.
pub(crate) const BAD_TOKEN: &str =
    "reef_ffffffffffffffff_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

/// Why a case failed or was skipped.
#[derive(Debug)]
pub(crate) enum CaseError {
    /// The store broke a rule the case names.
    Failed(String),
    /// The store declined a hook the case needs.
    Skipped(String),
}

impl CaseError {
    pub(crate) fn failed(message: impl Into<String>) -> Self {
        CaseError::Failed(message.into())
    }

    pub(crate) fn skipped(message: impl Into<String>) -> Self {
        CaseError::Skipped(message.into())
    }
}

impl fmt::Display for CaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CaseError::Failed(why) => write!(f, "failed: {why}"),
            CaseError::Skipped(why) => write!(f, "skipped: {why}"),
        }
    }
}

impl From<Status> for CaseError {
    fn from(status: Status) -> Self {
        let detail = reef_api::error::detail(&status);
        let detail = detail.map_or_else(String::new, |detail| {
            format!(
                " reason={:?} kind={:?} metadata={:?}",
                detail.reason,
                reef_api::v1::ErrorKind::try_from(detail.kind).ok(),
                detail.metadata
            )
        });
        CaseError::Failed(format!(
            "unexpected gRPC error: code={:?} message={:?}{detail}",
            status.code(),
            status.message()
        ))
    }
}

impl From<String> for CaseError {
    fn from(message: String) -> Self {
        CaseError::Failed(message)
    }
}

/// Finishes a case whose hook-free assertions passed: `Skipped` naming every
/// hook-dependent part that could not run, or `Passed` when none was skipped.
pub(crate) fn finish(skips: &[String]) -> Result<(), CaseError> {
    if skips.is_empty() {
        Ok(())
    } else {
        Err(CaseError::Skipped(skips.join("; ")))
    }
}

/// `condition`, or a failure naming `message`.
pub(crate) fn ensure(condition: bool, message: impl Into<String>) -> Result<(), CaseError> {
    if condition {
        Ok(())
    } else {
        Err(CaseError::Failed(message.into()))
    }
}

/// `value`, or a failure naming `message`.
pub(crate) fn need<T>(value: Option<T>, message: impl Into<String>) -> Result<T, CaseError> {
    value.ok_or_else(|| CaseError::Failed(message.into()))
}

/// `result`, or a failure naming `what` and the status.
pub(crate) fn ok<T>(what: &str, result: Result<T, Status>) -> Result<T, CaseError> {
    result.map_err(|status| {
        let detail = reef_api::error::detail(&status).map(|detail| {
            format!(
                " (reason={:?}, metadata={:?})",
                detail.reason, detail.metadata
            )
        });
        CaseError::Failed(format!(
            "{what} failed: code={:?} message={:?}{}",
            status.code(),
            status.message(),
            detail.unwrap_or_default()
        ))
    })
}

/// `result` must be the error `code`, `kind` and `reason`.
pub(crate) fn expect_error(
    what: &str,
    result: Result<impl fmt::Debug, Status>,
    code: tonic::Code,
    kind: reef_api::v1::ErrorKind,
    reason: &str,
) -> Result<reef_api::v1::ErrorDetail, CaseError> {
    let status = match result {
        Ok(value) => {
            return Err(CaseError::Failed(format!(
                "{what} succeeded with {value:?}, expected {reason:?}"
            )));
        }
        Err(status) => status,
    };
    ensure(
        status.code() == code,
        format!(
            "{what}: code is {:?}, expected {code:?} ({status:?})",
            status.code()
        ),
    )?;
    let detail = need(
        reef_api::error::detail(&status),
        format!("{what}: status carries no ErrorDetail"),
    )?;
    ensure(
        detail.kind == i32::from(kind),
        format!(
            "{what}: kind is {:?}, expected {kind:?}",
            reef_api::v1::ErrorKind::try_from(detail.kind).ok()
        ),
    )?;
    ensure(
        detail.reason == reason,
        format!("{what}: reason is {:?}, expected {reason:?}", detail.reason),
    )?;
    Ok(detail)
}

/// What the suite has seen, across every case.
#[derive(Default)]
struct Stats {
    max_response: AtomicUsize,
    responses: AtomicUsize,
}

/// The connected suite client.
pub(crate) struct Suite {
    pub(crate) tokens: Tokens,
    pub(crate) control: Option<Arc<dyn Control>>,
    channel: Channel,
    call_timeout: Duration,
    run_id: String,
    counter: AtomicU32,
    stats: Mutex<Stats>,
}

impl Suite {
    /// Connects to `endpoint` over TLS, pinned by SPKI.
    pub(crate) async fn connect(
        endpoint: &Endpoint,
        tokens: &Tokens,
        call_timeout: Duration,
    ) -> Result<Suite, String> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = PinVerifier {
            pin: endpoint.pin.clone(),
            algorithms: provider.signature_verification_algorithms,
        };
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .map_err(|error| format!("TLS versions: {error}"))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        config.alpn_protocols = vec![b"h2".to_vec()];
        let connector = TlsConnector {
            config: Arc::new(config),
            server_name: ServerName::try_from("localhost".to_owned())
                .map_err(|error| format!("server name: {error}"))?,
        };
        let channel = TonicEndpoint::from_shared(endpoint.url.clone())
            .map_err(|error| format!("endpoint URL: {error}"))?
            .connect_with_connector(connector)
            .await
            .map_err(|error| format!("connect {}: {error}", endpoint.url))?;
        let run_id = format!(
            "{:08x}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        );
        Ok(Suite {
            tokens: tokens.clone(),
            control: endpoint.control.clone(),
            channel,
            call_timeout,
            run_id,
            counter: AtomicU32::new(0),
            stats: Mutex::new(Stats::default()),
        })
    }

    /// The connection the suite calls over.
    #[cfg(test)]
    pub(crate) fn channel(&self) -> Channel {
        self.channel.clone()
    }

    /// Runs one suite call under the configured timeout.
    async fn call<F, T>(&self, future: F) -> Result<T, Status>
    where
        F: Future<Output = Result<T, Status>>,
    {
        match tokio::time::timeout(self.call_timeout, future).await {
            Ok(result) => result,
            Err(_) => Err(Status::deadline_exceeded(format!(
                "the suite's {:?} per-call timeout expired",
                self.call_timeout
            ))),
        }
    }

    fn record<T: prost::Message>(&self, message: &T) {
        let len = message.encoded_len();
        let stats = self.stats.lock().unwrap_or_else(PoisonError::into_inner);
        stats.responses.fetch_add(1, Ordering::Relaxed);
        stats.max_response.fetch_max(len, Ordering::Relaxed);
    }

    /// The largest response message encoded size the suite has seen.
    pub(crate) fn max_response_len(&self) -> usize {
        self.stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .max_response
            .load(Ordering::Relaxed)
    }

    /// How many responses the suite has recorded.
    pub(crate) fn responses_seen(&self) -> usize {
        self.stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .responses
            .load(Ordering::Relaxed)
    }

    /// The control hook, or a skip when the store declined all hooks.
    pub(crate) fn control(&self) -> Result<&Arc<dyn Control>, CaseError> {
        self.control
            .as_ref()
            .ok_or_else(|| CaseError::skipped("the store offers no test control hooks"))
    }

    /// A unique repository name for `suffix`.
    pub(crate) fn repo_name(&self, suffix: &str) -> String {
        format!("{suffix}-{}", self.run_id)
    }

    /// A unique lower-hex string for ids inside a case.
    pub(crate) fn unique_hex(&self) -> String {
        format!(
            "{}{:08x}",
            self.run_id,
            self.counter.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn request<T>(message: T, token: &str) -> tonic::Request<T> {
        let mut request = tonic::Request::new(message);
        if !token.is_empty() {
            let value = format!("Bearer {token}")
                .parse()
                .expect("a bearer header value");
            request.metadata_mut().insert("authorization", value);
        }
        request
    }

    /// Creates a fresh repository for a case with the admin token.
    pub(crate) async fn fresh_repo(
        &self,
        suffix: &str,
        default_bookmark: &str,
    ) -> Result<v1::Repository, CaseError> {
        let response = self
            .create_repository(
                &self.tokens.admin,
                &self.repo_name(suffix),
                1,
                default_bookmark,
            )
            .await?;
        need(
            response.repository,
            "CreateRepository returned no repository",
        )
    }

    pub(crate) async fn get_store_info(
        &self,
        token: &str,
    ) -> Result<v1::GetStoreInfoResponse, Status> {
        let mut client = RepositoryServiceClient::new(self.channel.clone());
        let response = self
            .call(client.get_store_info(Self::request(v1::GetStoreInfoRequest {}, token)))
            .await?;
        self.record(response.get_ref());
        Ok(response.into_inner())
    }

    pub(crate) async fn create_repository(
        &self,
        token: &str,
        name: &str,
        object_format: u32,
        default_bookmark: &str,
    ) -> Result<v1::CreateRepositoryResponse, Status> {
        let mut client = RepositoryServiceClient::new(self.channel.clone());
        let request = v1::CreateRepositoryRequest {
            name: name.to_owned(),
            object_format,
            default_bookmark: default_bookmark.to_owned(),
        };
        let response = self
            .call(client.create_repository(Self::request(request, token)))
            .await?;
        self.record(response.get_ref());
        Ok(response.into_inner())
    }

    pub(crate) async fn get_repository(
        &self,
        token: &str,
        repository: &str,
    ) -> Result<v1::GetRepositoryResponse, Status> {
        let mut client = RepositoryServiceClient::new(self.channel.clone());
        let request = v1::GetRepositoryRequest {
            repository: repository.to_owned(),
        };
        let response = self
            .call(client.get_repository(Self::request(request, token)))
            .await?;
        self.record(response.get_ref());
        Ok(response.into_inner())
    }

    pub(crate) async fn check_objects(
        &self,
        token: &str,
        repository: &str,
        ids: Vec<Vec<u8>>,
    ) -> Result<v1::CheckObjectsResponse, Status> {
        let mut client = ObjectServiceClient::new(self.channel.clone());
        let request = v1::CheckObjectsRequest {
            repository: repository.to_owned(),
            ids,
        };
        let response = self
            .call(client.check_objects(Self::request(request, token)))
            .await?;
        self.record(response.get_ref());
        Ok(response.into_inner())
    }

    pub(crate) async fn confirm_objects(
        &self,
        token: &str,
        repository: &str,
        ids: Vec<Vec<u8>>,
    ) -> Result<v1::ConfirmObjectsResponse, Status> {
        let request = Self::request(
            v1::ConfirmObjectsRequest {
                repository: repository.to_owned(),
                ids,
            },
            token,
        );
        let mut client = ObjectServiceClient::new(self.channel.clone());
        let response = self
            .call(async move { client.confirm_objects(request).await })
            .await?
            .into_inner();
        self.record(&response);
        Ok(response)
    }

    pub(crate) async fn put_objects(
        &self,
        token: &str,
        repository: &str,
        objects: Vec<Vec<u8>>,
        parts: Vec<v1::ObjectPart>,
    ) -> Result<v1::PutObjectsResponse, Status> {
        let mut client = ObjectServiceClient::new(self.channel.clone());
        let request = v1::PutObjectsRequest {
            repository: repository.to_owned(),
            objects,
            parts,
        };
        let response = self
            .call(client.put_objects(Self::request(request, token)))
            .await?;
        self.record(response.get_ref());
        Ok(response.into_inner())
    }

    pub(crate) async fn fetch_objects(
        &self,
        token: &str,
        request: v1::FetchObjectsRequest,
    ) -> Result<Streaming<v1::FetchObjectsResponse>, Status> {
        let mut client = ObjectServiceClient::new(self.channel.clone());
        let response = self
            .call(client.fetch_objects(Self::request(request, token)))
            .await?;
        Ok(response.into_inner())
    }

    pub(crate) async fn fetch_commits(
        &self,
        token: &str,
        request: v1::FetchCommitsRequest,
    ) -> Result<Streaming<v1::FetchCommitsResponse>, Status> {
        let mut client = ObjectServiceClient::new(self.channel.clone());
        let response = self
            .call(client.fetch_commits(Self::request(request, token)))
            .await?;
        Ok(response.into_inner())
    }

    /// The next frame of `stream`, recorded in the suite's sizes, under the
    /// per-call timeout, with a gRPC error kept as a status for cases that
    /// assert an error reason mid-stream.
    pub(crate) async fn next_frame_status<T: prost::Message + Default>(
        &self,
        stream: &mut Streaming<T>,
    ) -> Result<Option<T>, Status> {
        match tokio::time::timeout(self.call_timeout, stream.message()).await {
            Ok(Ok(Some(message))) => {
                self.record(&message);
                Ok(Some(message))
            }
            Ok(Ok(None)) => Ok(None),
            Ok(Err(status)) => Err(status),
            Err(_) => Err(Status::deadline_exceeded(format!(
                "no stream frame within the suite's {:?} per-call timeout",
                self.call_timeout
            ))),
        }
    }

    /// The next frame of `stream`, recorded in the suite's sizes, under the
    /// per-call timeout.
    pub(crate) async fn next_frame<T: prost::Message + Default>(
        &self,
        stream: &mut Streaming<T>,
    ) -> Result<Option<T>, CaseError> {
        self.next_frame_status(stream)
            .await
            .map_err(CaseError::from)
    }

    /// Calls `path` on the server; used to check that an undeclared method is
    /// refused before any handler and that a declared `reef.api.v1` path is
    /// `NOT_IMPLEMENTED`.
    pub(crate) async fn call_unknown(&self, path: &'static str, token: &str) -> Result<(), Status> {
        let mut grpc = tonic::client::Grpc::new(self.channel.clone());
        let codec =
            tonic_prost::ProstCodec::<v1::GetStoreInfoRequest, v1::GetStoreInfoResponse>::default();
        let url = path
            .parse()
            .map_err(|_| Status::internal(format!("bad path {path}")))?;
        let request = Self::request(v1::GetStoreInfoRequest {}, token);
        let future = async {
            grpc.ready()
                .await
                .map_err(|error| Status::unavailable(error.to_string()))?;
            grpc.unary(request, url, codec).await
        };
        let response = self.call(future).await?;
        self.record(response.get_ref());
        Ok(())
    }

    pub(crate) async fn list_refs(
        &self,
        token: &str,
        request: v1::ListRefsRequest,
    ) -> Result<v1::ListRefsResponse, Status> {
        let mut client = RefServiceClient::new(self.channel.clone());
        let response = self
            .call(client.list_refs(Self::request(request, token)))
            .await?;
        self.record(response.get_ref());
        Ok(response.into_inner())
    }

    pub(crate) async fn update_refs(
        &self,
        token: &str,
        request: v1::UpdateRefsRequest,
    ) -> Result<v1::UpdateRefsResponse, Status> {
        let mut client = RefServiceClient::new(self.channel.clone());
        let response = self
            .call(client.update_refs(Self::request(request, token)))
            .await?;
        self.record(response.get_ref());
        Ok(response.into_inner())
    }

    pub(crate) async fn list_store_operations(
        &self,
        token: &str,
        request: v1::ListStoreOperationsRequest,
    ) -> Result<v1::ListStoreOperationsResponse, Status> {
        let mut client = LogServiceClient::new(self.channel.clone());
        let response = self
            .call(client.list_store_operations(Self::request(request, token)))
            .await?;
        self.record(response.get_ref());
        Ok(response.into_inner())
    }

    pub(crate) async fn subscribe_store_operations(
        &self,
        token: &str,
        request: v1::SubscribeStoreOperationsRequest,
    ) -> Result<Streaming<v1::SubscribeStoreOperationsResponse>, Status> {
        let mut client = LogServiceClient::new(self.channel.clone());
        let response = self
            .call(client.subscribe_store_operations(Self::request(request, token)))
            .await?;
        Ok(response.into_inner())
    }

    pub(crate) async fn put_attestations(
        &self,
        token: &str,
        request: v1::PutAttestationsRequest,
    ) -> Result<v1::PutAttestationsResponse, Status> {
        let mut client = AttestationServiceClient::new(self.channel.clone());
        let response = self
            .call(client.put_attestations(Self::request(request, token)))
            .await?;
        self.record(response.get_ref());
        Ok(response.into_inner())
    }

    pub(crate) async fn list_attestations(
        &self,
        token: &str,
        request: v1::ListAttestationsRequest,
    ) -> Result<v1::ListAttestationsResponse, Status> {
        let mut client = AttestationServiceClient::new(self.channel.clone());
        let response = self
            .call(client.list_attestations(Self::request(request, token)))
            .await?;
        self.record(response.get_ref());
        Ok(response.into_inner())
    }
}

/// `sha256:` and lowercase hex of the leaf certificate's SPKI.
fn fingerprint(leaf: &[u8]) -> Option<String> {
    let der = CertificateDer::from(leaf);
    let cert = webpki::EndEntityCert::try_from(&der).ok()?;
    let digest = ring::digest::digest(
        &ring::digest::SHA256,
        cert.subject_public_key_info().as_ref(),
    );
    let hex = digest
        .as_ref()
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            use fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
            out
        });
    Some(format!("sha256:{hex}"))
}

#[derive(Debug)]
struct PinVerifier {
    pin: String,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let presented = fingerprint(end_entity.as_ref())
            .ok_or_else(|| rustls::Error::General("the certificate does not parse".to_owned()))?;
        if presented == self.pin {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "the store presented {presented}, not the pinned {}",
                self.pin
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

#[derive(Clone)]
struct TlsConnector {
    config: Arc<rustls::ClientConfig>,
    server_name: ServerName<'static>,
}

impl Service<http::Uri> for TlsConnector {
    type Response = hyper_util::rt::TokioIo<tokio_rustls::client::TlsStream<TcpStream>>;
    type Error = Box<dyn std::error::Error + Send + Sync>;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: http::Uri) -> Self::Future {
        let config = Arc::clone(&self.config);
        let server_name = self.server_name.clone();
        Box::pin(async move {
            let host = uri.host().unwrap_or("127.0.0.1").to_owned();
            let port = uri.port_u16().unwrap_or(443);
            let tcp = TcpStream::connect((host.as_str(), port)).await?;
            tcp.set_nodelay(true)?;
            let connector = tokio_rustls::TlsConnector::from(config);
            let stream = connector.connect(server_name, tcp).await?;
            Ok(hyper_util::rt::TokioIo::new(stream))
        })
    }
}

/// A duration from milliseconds.
pub(crate) fn millis(ms: i64) -> Duration {
    Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

#[allow(dead_code, reason = "used by cases that report timing")]
pub(crate) const _KEEPALIVE_LIMIT: Duration = Duration::from_secs(15);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance::Options;

    #[tokio::test]
    async fn per_call_timeout_fails_a_pending_call() {
        let options = Options::default();
        assert_eq!(options.call_timeout, Duration::from_secs(30));
        let channel = TonicEndpoint::from_static("http://127.0.0.1:1").connect_lazy();
        let suite = Suite {
            tokens: Tokens {
                read: "read".to_owned(),
                write: "write".to_owned(),
                write_two: "write_two".to_owned(),
                admin: "admin".to_owned(),
            },
            control: None,
            channel,
            call_timeout: Duration::from_millis(20),
            run_id: "test".to_owned(),
            counter: AtomicU32::new(0),
            stats: Mutex::new(Stats::default()),
        };
        let result: Result<(), Status> = suite.call(std::future::pending()).await;
        assert_eq!(result.unwrap_err().code(), tonic::Code::DeadlineExceeded);
    }
}
