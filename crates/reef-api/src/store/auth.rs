//! The store protocol's auth seam (R4.01, ADR 0127 decision 4).
//!
//! A store resolves every call's `authorization: Bearer <credential>` to a
//! `Caller` through an `Authenticator`, and asks an `Authorizer`
//! whether that caller may call the method, before the handler runs. The
//! layer here is the same shape as the daemon's remote gate: it strips the
//! `authorization` header, resolves the caller, and puts it in the
//! request's extensions, which no client can set.
//!
//! R4.01's only `Authorizer` is `ScopeAuthorizer`, which compares the
//! token's scope with the method's `(reef.api.v1.access)` and nothing else.
//! R4.09 replaces it with per-repository roles and links tokens to
//! identities; neither changes a message.
//!
//! The layer fails closed: a gRPC health, reflection or metrics service, or
//! any other non-store service, must be declared in the access tables or
//! mounted outside `AuthLayer`. Declared `reef.api.v1` methods pass the
//! layer even though the store serves none yet; they answer `UNIMPLEMENTED`
//! until R4.11 and R4.13 serve them (with reason `NOT_IMPLEMENTED`), and
//! undeclared methods answer `UNIMPLEMENTED` with reason `UNKNOWN_METHOD`.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use tonic::Status;
use tonic::codegen::Service;
use tonic::codegen::http::{self, header};
use tower_layer::Layer;

use crate::v1;

/// What a store token grants (ADR 0127 decision 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    /// `ACCESS_READ` methods.
    Read,
    /// `ACCESS_READ` and `ACCESS_WRITE` methods.
    Write,
    /// Every method, `ACCESS_ADMIN` included. A store has no socket, so it
    /// serves ADMIN methods through an admin token.
    Admin,
}

impl Scope {
    /// Every scope, lowest first.
    pub const ALL: [Scope; 3] = [Scope::Read, Scope::Write, Scope::Admin];

    /// The name errors and the log use: `read`, `write` or `admin`.
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::Read => "read",
            Scope::Write => "write",
            Scope::Admin => "admin",
        }
    }

    /// Whether a token of this scope may call a method of `access`.
    pub fn allows(self, access: v1::Access) -> bool {
        match access {
            v1::Access::Read => true,
            v1::Access::Write => matches!(self, Scope::Write | Scope::Admin),
            v1::Access::Admin => self == Scope::Admin,
            v1::Access::Unspecified => false,
        }
    }
}

/// Who called a method, resolved from its bearer credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    /// The store's opaque id for the token, the caller of partial uploads
    /// and the author of the operations it records.
    pub token_id: String,
    /// The operator identity the token is linked to; `None` until R4.09
    /// links tokens to identities.
    pub identity_id: Option<String>,
    /// What the token grants.
    pub scope: Scope,
}

/// Why a token was refused, as `STORE_TOKEN_INVALID`'s `state` metadata
/// says it (ADR 0127 decision 15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenState {
    /// No token, a malformed one, an unknown id, or a wrong secret.
    Unknown,
    /// The token's own secret, after it expired.
    Expired,
    /// The token's own secret, after it was revoked.
    Revoked,
}

impl TokenState {
    /// The `state` metadata value: `unknown`, `expired` or `revoked`.
    pub fn as_str(self) -> &'static str {
        match self {
            TokenState::Unknown => "unknown",
            TokenState::Expired => "expired",
            TokenState::Revoked => "revoked",
        }
    }
}

/// A caller's role on one repository, lowest first. Only an authorizer that
/// keeps roles names one; `ScopeAuthorizer` keeps none (R4.09).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Role {
    /// Reads the repository.
    Read,
    /// Also writes it.
    Write,
    /// Also manages it.
    Maintain,
}

impl Role {
    /// The `role` metadata value: `read`, `write` or `maintain`.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Read => "read",
            Role::Write => "write",
            Role::Maintain => "maintain",
        }
    }
}

/// What an [`Authorizer`] is asked about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resource<'a> {
    /// The request has not been read, so what it names is not known. Its
    /// handler asks again, naming it, before it answers.
    Unread,
    /// The store as a whole: a call that names no repository.
    Store,
    /// The repository with this id, which exists.
    Repository(&'a str),
}

/// Why a call was refused at the auth seam.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuthError {
    /// The credential is missing, malformed, unknown, expired or revoked.
    TokenInvalid {
        /// Why, as `STORE_TOKEN_INVALID`'s `state` says.
        state: TokenState,
    },
    /// The caller's scope does not allow the method.
    Denied {
        /// The method's path.
        method: String,
        /// The method's access level.
        access: v1::Access,
        /// The caller's scope.
        scope: Scope,
    },
    /// The caller may see what it named and lacks the role the call needs.
    NoRole {
        /// The repository's id, or `None` for a role on the store as a whole.
        repository: Option<String>,
        /// The role the call needs.
        needed: Role,
    },
    /// The caller may not know that the repository exists. A handler answers
    /// it as it answers a repository that does not exist.
    Hidden,
}

impl AuthError {
    /// The `tonic::Status` the seam returns: `PERMISSION_DENIED` with
    /// reason `STORE_TOKEN_INVALID` for a bad token, with `ROLE_REQUIRED`
    /// for a missing role, and without a reason of this package for a scope
    /// below the method's access; `NOT_FOUND`, `REPOSITORY_NOT_FOUND`, for a
    /// hidden repository.
    pub fn status(&self) -> Status {
        let (message, reason, metadata) = match self {
            // A handler knows what the caller asked for and answers with its
            // own "no such repository". This one names nothing.
            AuthError::Hidden => {
                let message = self.to_string();
                let detail = v1::ErrorDetail {
                    kind: v1::ErrorKind::NotFound.into(),
                    reason: crate::error::REPOSITORY_NOT_FOUND.to_owned(),
                    chain: vec![message.clone()],
                    hint: String::new(),
                    next: Vec::new(),
                    metadata: BTreeMap::new(),
                };
                return crate::error::status(tonic::Code::NotFound, message, &detail);
            }
            AuthError::NoRole { repository, needed } => (
                self.to_string(),
                crate::error::ROLE_REQUIRED,
                repository
                    .iter()
                    .map(|id| ("repository".to_owned(), id.clone()))
                    .chain([("role".to_owned(), needed.as_str().to_owned())])
                    .collect(),
            ),
            AuthError::TokenInvalid { state } => (
                format!("the store refused this token ({})", state.as_str()),
                crate::error::STORE_TOKEN_INVALID,
                [("state".to_owned(), state.as_str().to_owned())]
                    .into_iter()
                    .collect(),
            ),
            AuthError::Denied {
                method,
                access,
                scope,
            } => (
                format!(
                    "a {} token cannot call {method}, which is {}",
                    scope.as_str(),
                    access_name(*access)
                ),
                "",
                [
                    ("method".to_owned(), method.clone()),
                    ("access".to_owned(), access_name(*access).to_owned()),
                    ("scope".to_owned(), scope.as_str().to_owned()),
                ]
                .into_iter()
                .collect(),
            ),
        };
        let detail = v1::ErrorDetail {
            kind: v1::ErrorKind::PermissionDenied.into(),
            reason: reason.to_owned(),
            chain: vec![message.clone()],
            hint: String::new(),
            next: Vec::new(),
            metadata,
        };
        crate::error::status(tonic::Code::PermissionDenied, message, &detail)
    }
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AuthError::TokenInvalid { state } => {
                write!(f, "the store refused this token ({})", state.as_str())
            }
            AuthError::Denied {
                method,
                access,
                scope,
            } => write!(
                f,
                "a {} token cannot call {method}, which is {}",
                scope.as_str(),
                access_name(*access)
            ),
            AuthError::NoRole { repository, needed } => {
                write!(f, "this call needs the {} role on ", needed.as_str())?;
                match repository {
                    Some(id) => write!(f, "repository {id}"),
                    None => f.write_str("the store"),
                }
            }
            AuthError::Hidden => f.write_str("no such repository"),
        }
    }
}

impl std::error::Error for AuthError {}

/// Resolves a bearer credential to its caller.
pub trait Authenticator: Send + Sync + 'static {
    /// The caller `bearer` names, or why it is not a live credential.
    ///
    /// A production implementation compares the credential against its stored
    /// secret with a constant-time comparison (it should hash the secret
    /// first and compare the digests, so an attacker cannot time a prefix).
    fn authenticate(&self, bearer: &str) -> Result<Caller, AuthError>;
}

/// Decides whether a caller may call a method.
pub trait Authorizer: Send + Sync + 'static {
    /// Whether `caller` may call `method` (a path such as
    /// `/reef.store.v1.ObjectService/PutObjects`) on `resource`, with
    /// `access`.
    ///
    /// The interceptor sees only the request's metadata, before its body is
    /// decoded, so it asks about [`Resource::Unread`]. The handler asks again
    /// with the whole store or the repository it names, before it answers
    /// (ADR 0127 decision 4). A call that passes the first question may be
    /// refused at the second.
    fn allow(
        &self,
        caller: &Caller,
        resource: Resource<'_>,
        access: v1::Access,
        method: &str,
    ) -> Result<(), AuthError>;
}

/// R4.01's only authorizer: the token's scope covers the method's access
/// and nothing else.
#[derive(Clone, Copy, Debug, Default)]
pub struct ScopeAuthorizer;

impl Authorizer for ScopeAuthorizer {
    fn allow(
        &self,
        caller: &Caller,
        _resource: Resource<'_>,
        access: v1::Access,
        method: &str,
    ) -> Result<(), AuthError> {
        if caller.scope.allows(access) {
            Ok(())
        } else {
            Err(AuthError::Denied {
                method: method.to_owned(),
                access,
                scope: caller.scope,
            })
        }
    }
}

/// The method's access, as errors and metadata name it.
fn access_name(access: v1::Access) -> &'static str {
    match access {
        v1::Access::Unspecified => "unknown",
        v1::Access::Read => "read",
        v1::Access::Write => "write",
        v1::Access::Admin => "admin",
    }
}

/// The `Bearer` credential in an `authorization` header value, as
/// [`AuthLayer`] reads it.
pub fn bearer_of(value: &str) -> Option<&str> {
    let (scheme, credential) = value.split_once(' ')?;
    let credential = credential.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !credential.is_empty()).then_some(credential)
}

/// The `UNIMPLEMENTED` status for a path under a Reef API package that names
/// no declared method: `UNIMPLEMENTED`, reason `UNKNOWN_METHOD`, metadata
/// `method`.
fn unknown_method(path: &str) -> Status {
    let path = &crate::error::echo(path);
    let message = format!("this store does not serve {path}");
    let detail = v1::ErrorDetail {
        kind: v1::ErrorKind::Unsupported.into(),
        reason: crate::error::UNKNOWN_METHOD.to_owned(),
        chain: vec![message.clone()],
        hint: String::new(),
        next: Vec::new(),
        metadata: [("method".to_owned(), path.to_owned())]
            .into_iter()
            .collect(),
    };
    crate::error::status(tonic::Code::Unimplemented, message, &detail)
}

/// The refusal for a path outside the Reef API packages' access tables: an
/// undeclared service is never reachable without authentication.
fn undeclared_path(path: &str) -> Status {
    let path = &crate::error::echo(path);
    let message = format!("this store refuses undeclared path {path}");
    let detail = v1::ErrorDetail {
        kind: v1::ErrorKind::PermissionDenied.into(),
        reason: String::new(),
        chain: vec![message.clone()],
        hint: String::new(),
        next: Vec::new(),
        metadata: [("method".to_owned(), path.to_owned())]
            .into_iter()
            .collect(),
    };
    crate::error::status(tonic::Code::PermissionDenied, message, &detail)
}

/// The tower layer that authenticates and authorizes every declared method.
///
/// It fails closed for every other path: a path under `reef.store.v1.` or
/// `reef.api.v1.` that names no declared method is `UNIMPLEMENTED` with
/// reason `UNKNOWN_METHOD`, as the remote gate answers a newer client, and
/// any other undeclared path is refused with `PERMISSION_DENIED` before the
/// inner service runs.
#[derive(Clone)]
pub struct AuthLayer {
    authenticator: Arc<dyn Authenticator>,
    authorizer: Arc<dyn Authorizer>,
}

impl AuthLayer {
    /// A layer over `authenticator` and `authorizer`.
    pub fn new(authenticator: Arc<dyn Authenticator>, authorizer: Arc<dyn Authorizer>) -> Self {
        AuthLayer {
            authenticator,
            authorizer,
        }
    }
}

impl<S> Layer<S> for AuthLayer {
    type Service = AuthService<S>;

    fn layer(&self, inner: S) -> AuthService<S> {
        AuthService {
            inner,
            authenticator: Arc::clone(&self.authenticator),
            authorizer: Arc::clone(&self.authorizer),
        }
    }
}

/// `AuthLayer`'s service: the remote gate's seam for a store.
#[derive(Clone)]
pub struct AuthService<S> {
    inner: S,
    authenticator: Arc<dyn Authenticator>,
    authorizer: Arc<dyn Authorizer>,
}

impl<S, B, ResBody> Service<http::Request<B>> for AuthService<S>
where
    S: Service<http::Request<B>, Response = http::Response<ResBody>> + Clone + Send + 'static,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
    B: Send + 'static,
    ResBody: Default + Send + 'static,
{
    type Response = http::Response<ResBody>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: http::Request<B>) -> Self::Future {
        let path = request.uri().path().to_owned();
        let authorization = request.headers_mut().remove(header::AUTHORIZATION);
        let Some(access) = crate::store_access(&path).or_else(|| crate::access(&path)) else {
            let status = if path.starts_with("/reef.store.v1.") || path.starts_with("/reef.api.v1.")
            {
                unknown_method(&path)
            } else {
                undeclared_path(&path)
            };
            return Box::pin(async move { Ok(status.into_http()) });
        };
        let resolved = authorization
            .as_ref()
            .and_then(|value| value.to_str().ok())
            .and_then(bearer_of)
            .ok_or(AuthError::TokenInvalid {
                state: TokenState::Unknown,
            })
            .and_then(|bearer| self.authenticator.authenticate(bearer))
            .and_then(|caller| {
                self.authorizer
                    .allow(&caller, Resource::Unread, access, &path)?;
                Ok(caller)
            });
        match resolved {
            Ok(caller) => {
                request.extensions_mut().insert(caller);
            }
            Err(error) => {
                let status = error.status();
                return Box::pin(async move { Ok(status.into_http()) });
            }
        }
        // The service that was polled ready serves this request; a clone
        // takes its place, as the remote gate does.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        Box::pin(async move { inner.call(request).await })
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::task::Waker;

    use super::*;

    struct OneToken {
        token: &'static str,
        caller: Caller,
    }

    impl Authenticator for OneToken {
        fn authenticate(&self, bearer: &str) -> Result<Caller, AuthError> {
            if bearer == self.token {
                Ok(self.caller.clone())
            } else {
                Err(AuthError::TokenInvalid {
                    state: TokenState::Unknown,
                })
            }
        }
    }

    fn caller(scope: Scope) -> Caller {
        Caller {
            token_id: "0123456789abcdef".to_owned(),
            identity_id: None,
            scope,
        }
    }

    #[test]
    fn scope_allows_only_its_access_and_below() {
        assert!(Scope::Read.allows(v1::Access::Read));
        assert!(!Scope::Read.allows(v1::Access::Write));
        assert!(!Scope::Read.allows(v1::Access::Admin));
        assert!(Scope::Write.allows(v1::Access::Read));
        assert!(Scope::Write.allows(v1::Access::Write));
        assert!(!Scope::Write.allows(v1::Access::Admin));
        assert!(Scope::Admin.allows(v1::Access::Read));
        assert!(Scope::Admin.allows(v1::Access::Write));
        assert!(Scope::Admin.allows(v1::Access::Admin));
        assert!(!Scope::Admin.allows(v1::Access::Unspecified));
    }

    #[test]
    fn scope_authorizer_names_the_method_and_scope() {
        let denied = ScopeAuthorizer
            .allow(
                &caller(Scope::Read),
                Resource::Repository("r"),
                v1::Access::Write,
                "/reef.store.v1.ObjectService/PutObjects",
            )
            .unwrap_err();
        assert_eq!(
            denied,
            AuthError::Denied {
                method: "/reef.store.v1.ObjectService/PutObjects".to_owned(),
                access: v1::Access::Write,
                scope: Scope::Read,
            }
        );
        let status = denied.status();
        assert_eq!(status.code(), tonic::Code::PermissionDenied);
        let detail = crate::error::detail(&status).unwrap();
        assert_eq!(detail.kind, i32::from(v1::ErrorKind::PermissionDenied));
        assert_eq!(detail.reason, "");
        assert_eq!(
            detail.metadata["method"],
            "/reef.store.v1.ObjectService/PutObjects"
        );
        assert_eq!(detail.metadata["access"], "write");
        assert_eq!(detail.metadata["scope"], "read");
    }

    #[test]
    fn a_refused_path_is_not_repeated_whole() {
        let long = "a".repeat(10_000);
        for status in [
            unknown_method(&format!("/reef.store.v1.{long}")),
            undeclared_path(&format!("/{long}")),
        ] {
            let size = status.message().len() + status.details().len();
            assert!(size < 2048, "{size}");
        }
    }

    #[test]
    fn a_missing_role_and_a_hidden_repository_name_their_reasons() {
        let status = AuthError::NoRole {
            repository: Some("00000000000000aa".to_owned()),
            needed: Role::Maintain,
        }
        .status();
        assert_eq!(status.code(), tonic::Code::PermissionDenied);
        let detail = crate::error::detail(&status).unwrap();
        assert_eq!(detail.reason, crate::error::ROLE_REQUIRED);
        assert_eq!(detail.metadata["repository"], "00000000000000aa");
        assert_eq!(detail.metadata["role"], "maintain");

        let status = AuthError::NoRole {
            repository: None,
            needed: Role::Write,
        }
        .status();
        let detail = crate::error::detail(&status).unwrap();
        assert!(!detail.metadata.contains_key("repository"), "{detail:?}");

        let status = AuthError::Hidden.status();
        assert_eq!(status.code(), tonic::Code::NotFound);
        let detail = crate::error::detail(&status).unwrap();
        assert_eq!(detail.kind, i32::from(v1::ErrorKind::NotFound));
        assert_eq!(detail.reason, crate::error::REPOSITORY_NOT_FOUND);
        assert!(detail.metadata.is_empty(), "{detail:?}");
    }

    #[test]
    fn token_invalid_carries_store_token_invalid_and_state() {
        for state in [
            TokenState::Unknown,
            TokenState::Expired,
            TokenState::Revoked,
        ] {
            let status = AuthError::TokenInvalid { state }.status();
            assert_eq!(status.code(), tonic::Code::PermissionDenied);
            let detail = crate::error::detail(&status).unwrap();
            assert_eq!(detail.kind, i32::from(v1::ErrorKind::PermissionDenied));
            assert_eq!(detail.reason, crate::error::STORE_TOKEN_INVALID);
            assert_eq!(detail.metadata["state"], state.as_str());
        }
    }

    /// An inner service that records whether it ran and what it saw.
    #[derive(Clone, Default)]
    struct Echo;

    impl Service<http::Request<()>> for Echo {
        type Response = http::Response<()>;
        type Error = Infallible;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: http::Request<()>) -> Self::Future {
            let seen = request
                .extensions()
                .get::<Caller>()
                .map_or_else(|| "none".to_owned(), |c| c.token_id.clone());
            let authorization = request.headers().get(header::AUTHORIZATION).is_some();
            std::future::ready(Ok(http::Response::builder()
                .header("x-seen-token", seen)
                .header("x-saw-authorization", authorization.to_string())
                .body(())
                .unwrap()))
        }
    }

    fn layer(scope: Scope) -> AuthLayer {
        AuthLayer::new(
            Arc::new(OneToken {
                token: "reef_0123456789abcdef_secret",
                caller: caller(scope),
            }),
            Arc::new(ScopeAuthorizer),
        )
    }

    fn poll<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("the echo service is always ready"),
        }
    }

    fn request(path: &str, bearer: Option<&str>) -> http::Request<()> {
        let mut request = http::Request::builder().uri(path).body(()).unwrap();
        if let Some(bearer) = bearer {
            request
                .headers_mut()
                .insert(header::AUTHORIZATION, bearer.parse().unwrap());
        }
        request
    }

    #[test]
    fn interceptor_resolves_strips_and_inserts_the_caller() {
        let mut service = layer(Scope::Write).layer(Echo);
        let response = poll(service.call(request(
            "/reef.store.v1.ObjectService/PutObjects",
            Some("Bearer reef_0123456789abcdef_secret"),
        )))
        .unwrap();
        assert_eq!(response.headers()["x-seen-token"], "0123456789abcdef");
        assert_eq!(response.headers()["x-saw-authorization"], "false");
    }

    #[test]
    fn interceptor_refuses_a_missing_bad_or_weak_credential() {
        let mut service = layer(Scope::Read).layer(Echo);
        // A declared method the token's scope does not allow.
        let denied = poll(service.call(request(
            "/reef.store.v1.ObjectService/PutObjects",
            Some("Bearer reef_0123456789abcdef_secret"),
        )))
        .unwrap();
        let visible = denied.extensions().get::<Status>();
        assert_eq!(
            visible.map(Status::code),
            Some(tonic::Code::PermissionDenied)
        );
        // No header and a bad token are both STORE_TOKEN_INVALID.
        for bearer in [None, Some("Bearer other"), Some("Basic x")] {
            let response =
                poll(service.call(request("/reef.store.v1.ObjectService/FetchObjects", bearer)))
                    .unwrap();
            let status = response.extensions().get::<Status>().unwrap();
            assert_eq!(status.code(), tonic::Code::PermissionDenied);
            assert_eq!(
                crate::error::detail(status).unwrap().reason,
                crate::error::STORE_TOKEN_INVALID
            );
        }
    }

    #[test]
    fn interceptor_fails_closed_for_undeclared_paths() {
        let mut service = layer(Scope::Admin).layer(Echo);
        for path in [
            "/reef.store.v1.ReferenceService/NoSuchMethod",
            "/reef.store.v1.NoSuchService/Ping",
            "/reef.api.v1.NoSuchService/Ping",
        ] {
            for bearer in [None, Some("Bearer reef_0123456789abcdef_secret")] {
                let response = poll(service.call(request(path, bearer))).unwrap();
                let status = response.extensions().get::<Status>().unwrap();
                assert_eq!(status.code(), tonic::Code::Unimplemented, "{path}");
                let detail = crate::error::detail(status).unwrap();
                assert_eq!(detail.kind, i32::from(v1::ErrorKind::Unsupported));
                assert_eq!(detail.reason, crate::error::UNKNOWN_METHOD);
                assert_eq!(detail.metadata["method"], path);
            }
        }
        for path in ["/grpc.health.v1.Health/Check", "/custom.Service/Ping"] {
            for bearer in [None, Some("Bearer reef_0123456789abcdef_secret")] {
                let response = poll(service.call(request(path, bearer))).unwrap();
                let status = response.extensions().get::<Status>().unwrap();
                assert_eq!(status.code(), tonic::Code::PermissionDenied, "{path}");
                let detail = crate::error::detail(status).unwrap();
                assert_eq!(detail.kind, i32::from(v1::ErrorKind::PermissionDenied));
                assert_eq!(detail.reason, "");
                assert_eq!(detail.metadata["method"], path);
            }
        }
    }
}
