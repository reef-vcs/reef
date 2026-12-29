//! A paired phone in tests (R3.40): pairing through the socket and the
//! remote listener, typed gRPC-web calls at the phone's origin, and its
//! passkey added and verified with the software authenticator.

#![allow(
    dead_code,
    unreachable_pub,
    reason = "each test file uses a different subset"
)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::net::SocketAddr;
use std::sync::Arc;

use http_body_util::{BodyExt as _, Full};
use hyper_util::rt::{TokioExecutor, TokioIo};
use reef_api::v1;
use reef_daemon::client::Client;
use reef_daemon::config::Config;
use reef_evidence::webauthn::testing::Authenticator;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tokio::net::TcpStream;
use tonic::codegen::Bytes;
use tonic::codegen::http::{self, HeaderMap, HeaderValue, Method};

/// `[remote] origin` of a phone's daemon in these tests, reached at another
/// port, as a phone behind a port forward is.
pub const ORIGIN: &str = "https://phone.test:7470";
/// The authority a phone sends.
pub const AT_ORIGIN: &str = "phone.test:7470";
/// The RP ID of a phone's passkeys.
pub const PHONE_RP: &str = "phone.test";

/// Turns the remote listener on, at a name and an origin a phone pairs at.
pub fn phone_daemon(config: &mut Config) {
    config.file.remote.enabled = true;
    "127.0.0.1:0".clone_into(&mut config.file.remote.listen);
    config.file.remote.names = vec!["localhost".to_owned(), "phone.test".to_owned()];
    ORIGIN.clone_into(&mut config.file.remote.origin);
}

/// Accepts any certificate: these tests check the daemon, not the client's
/// trust.
#[derive(Debug)]
struct AnyCert(rustls::crypto::WebPkiSupportedAlgorithms);

impl ServerCertVerifier for AnyCert {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

/// One gRPC-web request over TLS and HTTP/2 to `addr`, at `[remote]
/// origin`, with `bearer` and `agent` as its `reef-agent`: the response's
/// headers and whole body.
async fn post(
    addr: SocketAddr,
    path: &str,
    bearer: &str,
    agent: Option<&str>,
    body: Vec<u8>,
) -> (HeaderMap, Bytes) {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCert(
            provider.signature_verification_algorithms,
        )))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let tcp = TcpStream::connect(addr).await.unwrap();
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .unwrap();
    let (mut sender, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .unwrap();
    tokio::spawn(conn);
    let mut request = http::Request::builder()
        .method(Method::POST)
        .uri(format!("https://{AT_ORIGIN}{path}"))
        .header("host", AT_ORIGIN)
        .header("content-type", "application/grpc-web+proto")
        .header("origin", ORIGIN)
        .header("authorization", format!("Bearer {bearer}"));
    if let Some(agent) = agent {
        request = request.header("reef-agent", agent);
    }
    let request = request.body(Full::new(Bytes::from(body))).unwrap();
    let response = sender.send_request(request).await.unwrap();
    let (parts, body) = response.into_parts();
    (parts.headers, body.collect().await.unwrap().to_bytes())
}

/// A gRPC message frame around `message`.
fn frame(message: &impl prost::Message) -> Vec<u8> {
    let encoded = message.encode_to_vec();
    let mut framed = vec![0];
    framed.extend_from_slice(&u32::try_from(encoded.len()).unwrap().to_be_bytes());
    framed.extend(encoded);
    framed
}

/// A gRPC-web body's message and its trailers, as headers.
fn split(body: &[u8]) -> (Option<&[u8]>, HeaderMap) {
    let (mut message, mut trailers) = (None, HeaderMap::new());
    let mut rest = body;
    while rest.len() >= 5 {
        let flag = rest[0];
        let length = u32::from_be_bytes(rest[1..5].try_into().unwrap()) as usize;
        let payload = &rest[5..5 + length];
        if flag & 0x80 == 0 {
            message = Some(payload);
        } else {
            for line in String::from_utf8_lossy(payload).split("\r\n") {
                if let Some((name, value)) = line.split_once(':') {
                    trailers.insert(
                        http::HeaderName::from_bytes(name.trim().as_bytes()).unwrap(),
                        HeaderValue::from_str(value.trim()).unwrap(),
                    );
                }
            }
        }
        rest = &rest[5 + length..];
    }
    (message, trailers)
}

/// The remote listener's address once it listens.
pub async fn listening(daemon: &reef_daemon::testing::TestDaemon) -> SocketAddr {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(addr) = daemon.handle.state().remote.bound_addr() {
            return addr;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the remote listener never bound"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// A paired phone: its daemon's remote address and its token.
#[derive(Clone, Debug)]
pub struct Phone {
    /// The remote listener's address.
    pub addr: SocketAddr,
    /// The device's bearer string.
    pub token: String,
    /// Its token's id.
    pub token_id: String,
    /// Its name.
    pub name: String,
}

impl Phone {
    /// Calls `path` with `request` as this phone: the answer, or the status
    /// it was refused with.
    pub async fn call<Q: prost::Message, A: prost::Message + Default>(
        &self,
        path: &str,
        request: &Q,
    ) -> Result<A, tonic::Status> {
        self.send(None, path, request).await
    }

    /// [`Phone::call`] with a `reef-agent`, as a page script could send.
    pub async fn call_naming_agent<Q: prost::Message, A: prost::Message + Default>(
        &self,
        agent: &str,
        path: &str,
        request: &Q,
    ) -> Result<A, tonic::Status> {
        self.send(Some(agent), path, request).await
    }

    async fn send<Q: prost::Message, A: prost::Message + Default>(
        &self,
        agent: Option<&str>,
        path: &str,
        request: &Q,
    ) -> Result<A, tonic::Status> {
        let (headers, body) = post(self.addr, path, &self.token, agent, frame(request)).await;
        let (message, trailers) = split(&body);
        let refused = tonic::Status::from_header_map(&headers)
            .or_else(|| tonic::Status::from_header_map(&trailers))
            .filter(|status| status.code() != tonic::Code::Ok);
        if let Some(status) = refused {
            return Err(status);
        }
        Ok(A::decode(message.unwrap_or_default()).unwrap())
    }

    /// Registers `authenticator` at the phone's origin: the pending request
    /// a person on the daemon's machine approves.
    pub async fn add_passkey(
        &self,
        authenticator: &mut Authenticator,
    ) -> Result<v1::PasskeyRequest, tonic::Status> {
        let started: v1::StartPasskeyRegistrationResponse = self
            .call(
                "/reef.api.v1.IdentityService/StartPasskeyRegistration",
                &v1::StartPasskeyRegistrationRequest::default(),
            )
            .await?;
        assert_eq!(started.rp_id, PHONE_RP);
        assert!(
            !started.needs_approval,
            "a device's add is approved on the Mac"
        );
        let challenge: [u8; 32] = started.challenge.try_into().unwrap();
        let registered = authenticator.register(PHONE_RP, ORIGIN, &challenge);
        let answer: v1::RegisterPasskeyResponse = self
            .call(
                "/reef.api.v1.IdentityService/RegisterPasskey",
                &v1::RegisterPasskeyRequest {
                    challenge: challenge.to_vec(),
                    label: format!("{} Face ID", self.name),
                    client_data_json: registered.client_data_json,
                    authenticator_data: registered.authenticator_data,
                    public_key: registered.public_key,
                    algorithm: i32::try_from(registered.algorithm).unwrap(),
                    approval: None,
                },
            )
            .await?;
        assert!(
            answer.passkey.is_none(),
            "nothing is stored before the Mac approves"
        );
        Ok(answer.pending.unwrap())
    }

    /// Verifies this phone with `authenticator`'s touch: when the
    /// verification ends.
    pub async fn verify(
        &self,
        authenticator: &mut Authenticator,
    ) -> Result<v1::VerifyDeviceResponse, tonic::Status> {
        let started: v1::StartDeviceVerificationResponse = self
            .call(
                "/reef.api.v1.IdentityService/StartDeviceVerification",
                &v1::StartDeviceVerificationRequest {},
            )
            .await?;
        let signed: [u8; 32] = started.assertion_challenge.clone().try_into().unwrap();
        self.call(
            "/reef.api.v1.IdentityService/VerifyDevice",
            &v1::VerifyDeviceRequest {
                challenge: started.challenge,
                assertion: Some(assert(authenticator, PHONE_RP, ORIGIN, &signed)),
            },
        )
        .await
    }
}

/// `authenticator`'s assertion over `challenge` at `rp` and `origin`.
pub fn assert(
    authenticator: &mut Authenticator,
    rp: &str,
    origin: &str,
    challenge: &[u8; 32],
) -> v1::PasskeyAssertion {
    let asserted = authenticator.assert(rp, origin, challenge);
    v1::PasskeyAssertion {
        credential_id: authenticator.credential_id().to_vec(),
        authenticator_data: asserted.authenticator_data,
        client_data_json: asserted.client_data_json,
        signature: asserted.signature,
    }
}

/// Pairs a phone named `name` through `client` (the socket) and the remote
/// listener at `addr`, for the daemon's default person.
pub async fn pair(client: &Client, addr: SocketAddr, name: &str) -> Phone {
    pair_for(client, addr, name, "").await
}

/// [`pair`], for the person `identity`.
pub async fn pair_for(client: &Client, addr: SocketAddr, name: &str, identity: &str) -> Phone {
    let code = client
        .start_pairing(name, identity, None)
        .await
        .unwrap()
        .code;
    let (headers, body) = post(
        addr,
        "/reef.api.v1.RemoteService/RedeemPairing",
        &format!("reef_pair_{code}"),
        None,
        frame(&v1::RedeemPairingRequest {}),
    )
    .await;
    assert!(
        tonic::Status::from_header_map(&headers)
            .is_none_or(|status| status.code() == tonic::Code::Ok),
        "{headers:?}"
    );
    let answer: v1::RedeemPairingResponse =
        prost::Message::decode(split(&body).0.unwrap()).unwrap();
    let token = answer.token.unwrap();
    Phone {
        addr,
        token: answer.secret,
        token_id: token.id,
        name: name.to_owned(),
    }
}

/// The phone's passkey approved on the daemon's machine through `client`
/// (the socket), which may confirm only while the identity has no local
/// passkey.
pub async fn confirm(client: &Client, request: &v1::PasskeyRequest) -> v1::PasskeyRequest {
    client
        .resolve_passkey_request(v1::ResolvePasskeyRequestRequest {
            id: request.id.clone(),
            resolution: Some(v1::resolve_passkey_request_request::Resolution::Confirm(
                true,
            )),
        })
        .await
        .unwrap()
        .request
        .unwrap()
}

/// A phone paired at `addr` with its passkey `authenticator` added and
/// confirmed on the socket, verified.
pub async fn verified_phone(
    client: &Client,
    addr: SocketAddr,
    name: &str,
    authenticator: &mut Authenticator,
) -> Phone {
    let phone = pair(client, addr, name).await;
    let request = phone.add_passkey(authenticator).await.unwrap();
    let approved = confirm(client, &request).await;
    assert_eq!(approved.state(), v1::PasskeyRequestState::Approved);
    phone.verify(authenticator).await.unwrap();
    phone
}
