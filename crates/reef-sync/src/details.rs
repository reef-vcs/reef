//! Drops a `grpc-status-details-bin` that is not base64 before tonic reads
//! it: tonic panics on one.

use std::pin::Pin;
use std::task::{Context, Poll};

use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use http_body_util::BodyExt as _;
use tonic::body::Body;
use tonic::codegen::{Service, http};
use tonic::transport::Channel;

const DETAILS: &str = "grpc-status-details-bin";

/// The alphabet and padding tonic reads the header with.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Rewrites the header as tonic is sure to read it, or drops it.
fn clean(headers: &mut http::HeaderMap) {
    let Some(details) = headers.get(DETAILS) else {
        return;
    };
    let readable = BASE64
        .decode(details.as_bytes())
        .ok()
        .and_then(|bytes| http::HeaderValue::from_str(&BASE64.encode(bytes)).ok());
    headers.remove(DETAILS);
    if let Some(details) = readable {
        headers.insert(DETAILS, details);
    }
}

/// A [`Channel`] whose answers carry no details tonic would panic on, in
/// their headers or their trailers.
#[derive(Clone, Debug)]
pub(crate) struct Sanitized(pub(crate) Channel);

impl Service<http::Request<Body>> for Sanitized {
    type Response = http::Response<Body>;
    type Error = tonic::transport::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Service::poll_ready(&mut self.0, context)
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        let answer = Service::call(&mut self.0, request);
        Box::pin(async move {
            let (mut head, body) = answer.await?.into_parts();
            clean(&mut head.headers);
            let body = body.map_frame(|mut frame| {
                if let Some(trailers) = frame.trailers_mut() {
                    clean(trailers);
                }
                frame
            });
            Ok(http::Response::from_parts(head, Body::new(body)))
        })
    }
}
