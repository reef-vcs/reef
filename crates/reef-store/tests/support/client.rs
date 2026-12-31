//! A gRPC client of a served store: TLS pinned to its key, as a daemon's is,
//! and a bearer token.

use std::net::SocketAddr;

use hyper_util::rt::TokioIo;
use reef_api::store::auth::Scope;
use reef_api::store::v1;
use reef_api::store::v1::repository_service_client::RepositoryServiceClient;
use reef_client::remote::{RemoteUrl, tls_connect};
use reef_store::clock::SystemClock;
use reef_store::config::Config;
use tonic::transport::{Channel, Endpoint};
use tonic::{Request, Status};
use tower::service_fn;

/// A token of `scope`, minted as `token create` does.
pub(crate) async fn token(config: &Config, scope: Scope) -> String {
    reef_store::create_token(config, &SystemClock, scope, "a test", None)
        .await
        .unwrap()
        .token
        .to_string()
}

/// A connection to `address` that trusts only the key pinned as `pin`.
pub(crate) async fn connect(
    address: SocketAddr,
    pin: &str,
) -> Result<Channel, tonic::transport::Error> {
    let url = RemoteUrl::parse(&format!("https://{address}")).expect("a URL");
    let pin = pin.to_owned();
    Endpoint::from_shared(format!("http://{address}"))
        .expect("a URL")
        .connect_with_connector(service_fn(move |_| {
            let (url, pin) = (url.clone(), pin.clone());
            async move {
                tls_connect(&url, Some(&pin))
                    .await
                    .map(TokioIo::new)
                    .map_err(|refused| match refused {
                        Ok(failure) => std::io::Error::other(failure),
                        Err(error) => error,
                    })
            }
        }))
        .await
}

pub(crate) fn request<T>(message: T, token: &str) -> Request<T> {
    let mut request = Request::new(message);
    request.metadata_mut().insert(
        "authorization",
        format!("Bearer {token}").parse().expect("a header"),
    );
    request
}

pub(crate) async fn store_info(
    channel: &Channel,
    token: &str,
) -> Result<v1::GetStoreInfoResponse, Status> {
    RepositoryServiceClient::new(channel.clone())
        .get_store_info(request(v1::GetStoreInfoRequest {}, token))
        .await
        .map(tonic::Response::into_inner)
}

pub(crate) async fn create(
    channel: &Channel,
    token: &str,
    name: &str,
) -> Result<v1::CreateRepositoryResponse, Status> {
    RepositoryServiceClient::new(channel.clone())
        .create_repository(request(super::store::create_request(name), token))
        .await
        .map(tonic::Response::into_inner)
}

pub(crate) async fn get(
    channel: &Channel,
    token: &str,
    repository: &str,
) -> Result<v1::GetRepositoryResponse, Status> {
    let message = v1::GetRepositoryRequest {
        repository: repository.to_owned(),
    };
    RepositoryServiceClient::new(channel.clone())
        .get_repository(request(message, token))
        .await
        .map(tonic::Response::into_inner)
}

/// Calls `path` with an empty message, whatever the method takes.
pub(crate) async fn call(channel: &Channel, token: &str, path: &str) -> Result<(), Status> {
    let mut client = tonic::client::Grpc::new(channel.clone());
    client
        .ready()
        .await
        .map_err(|error| Status::unknown(error.to_string()))?;
    let path = path.parse().expect("a method path");
    client
        .unary::<(), (), _>(request((), token), path, tonic_prost::ProstCodec::default())
        .await
        .map(drop)
}
