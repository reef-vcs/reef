//! The gRPC layer that answers declared `reef.api.v1` paths
//! `NOT_IMPLEMENTED` (ADR 0127 decision 1; ADR 0129 decision 1).

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use tonic::Status;
use tonic::body::Body;
use tonic::codegen::Service;
use tonic::codegen::http;

/// A tower layer that rewrites a bare `UNIMPLEMENTED` on a declared
/// `reef.api.v1` path into `UNIMPLEMENTED` with reason `NOT_IMPLEMENTED` and
/// metadata `method`.
#[derive(Clone, Copy, Debug, Default)]
pub struct NotImplementedLayer;

impl<S> tower::Layer<S> for NotImplementedLayer {
    type Service = NotImplemented<S>;

    fn layer(&self, inner: S) -> NotImplemented<S> {
        NotImplemented { inner }
    }
}

/// [`NotImplementedLayer`]'s service.
#[derive(Clone, Debug)]
pub struct NotImplemented<S> {
    inner: S,
}

impl<S> Service<http::Request<Body>> for NotImplemented<S>
where
    S: Service<http::Request<Body>, Response = http::Response<Body>> + Clone + Send + 'static,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
{
    type Response = http::Response<Body>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        let path = request.uri().path().to_owned();
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        Box::pin(async move {
            let response = inner.call(request).await?;
            if bare_unimplemented(&response) && reef_api::access(&path).is_some() {
                return Ok(not_implemented(&path).into_http());
            }
            Ok(response)
        })
    }
}

fn bare_unimplemented(response: &http::Response<Body>) -> bool {
    let headers = response.headers();
    headers
        .get("grpc-status")
        .is_some_and(|code| code.as_bytes() == b"12")
        && !headers.contains_key("grpc-status-details-bin")
}

/// The `UNIMPLEMENTED` status for a declared `reef.api.v1` path this store
/// does not serve: reason `NOT_IMPLEMENTED`, metadata `method`.
pub fn not_implemented(path: &str) -> Status {
    let message = format!("{path} is not implemented by this store");
    let detail = reef_api::v1::ErrorDetail {
        kind: reef_api::v1::ErrorKind::Unsupported.into(),
        reason: reef_api::error::NOT_IMPLEMENTED.to_owned(),
        chain: vec![message.clone()],
        hint: String::new(),
        next: Vec::new(),
        metadata: [("method".to_owned(), path.to_owned())]
            .into_iter()
            .collect(),
    };
    reef_api::error::status(tonic::Code::Unimplemented, message, &detail)
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use tower::Layer as _;

    use super::*;

    #[test]
    fn a_declared_path_gains_not_implemented() {
        let path = reef_api::methods().next().expect("a reef.api.v1 method");
        let status = not_implemented(path);
        assert_eq!(status.code(), tonic::Code::Unimplemented);
        let detail = reef_api::error::detail(&status).expect("ErrorDetail");
        assert_eq!(detail.kind, i32::from(reef_api::v1::ErrorKind::Unsupported));
        assert_eq!(detail.reason, reef_api::error::NOT_IMPLEMENTED);
        assert_eq!(
            detail.metadata.get("method").map(String::as_str),
            Some(path)
        );

        // The layer rewrites a bare UNIMPLEMENTED on a declared reef.api.v1
        // path and leaves undeclared paths and other statuses alone.
        let inner = tower::service_fn(|_: http::Request<Body>| async {
            let mut response = http::Response::new(Body::default());
            response
                .headers_mut()
                .insert("grpc-status", "12".parse().expect("a valid header"));
            Ok::<_, Infallible>(response)
        });
        let mut service = NotImplementedLayer.layer(inner);
        let request = http::Request::builder()
            .uri(path)
            .body(Body::default())
            .expect("a request");
        let response = pollster::block_on(async {
            std::future::poll_fn(|cx| service.poll_ready(cx))
                .await
                .expect("ready");
            service.call(request).await.expect("answered")
        });
        let headers = response.headers();
        assert_eq!(
            headers
                .get("grpc-status")
                .and_then(|value| value.to_str().ok()),
            Some("12")
        );
        let details = headers
            .get("grpc-status-details-bin")
            .expect("a rewritten status carries its detail");
        let status = Status::from_header_map(headers).expect("a gRPC status");
        assert_eq!(status.code(), tonic::Code::Unimplemented);
        assert!(!details.is_empty());
        let detail = reef_api::error::detail(&status).expect("ErrorDetail");
        assert_eq!(detail.reason, reef_api::error::NOT_IMPLEMENTED);
        assert_eq!(
            detail.metadata.get("method").map(String::as_str),
            Some(path)
        );

        let mut service =
            NotImplementedLayer.layer(tower::service_fn(|_: http::Request<Body>| async {
                let mut response = http::Response::new(Body::default());
                response
                    .headers_mut()
                    .insert("grpc-status", "12".parse().expect("a valid header"));
                Ok::<_, Infallible>(response)
            }));
        let undeclared = http::Request::builder()
            .uri("/reef.api.v1.NoService/Nope")
            .body(Body::default())
            .expect("a request");
        let response = pollster::block_on(async {
            std::future::poll_fn(|cx| service.poll_ready(cx))
                .await
                .expect("ready");
            service.call(undeclared).await.expect("answered")
        });
        assert!(
            !response.headers().contains_key("grpc-status-details-bin"),
            "an undeclared path is not rewritten"
        );
    }
}
