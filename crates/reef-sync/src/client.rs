//! The connection to a store: who the token goes to, the store's limits, and
//! the retry loop every call shares. The calls on one repository are in the
//! submodules.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use reef_api::store::v1;
use reef_api::store::v1::repository_service_client::RepositoryServiceClient;
use reef_client::remote::{RemoteUrl, TlsFailure, Token, tls_connect};
use reef_store_core::limits::{
    MAX_BATCH_BYTES, MAX_BATCH_ENTRIES, MAX_CHECK_IDS, MAX_OBJECT, MAX_PART,
};
use reef_store_core::names::{hash_hex, is_bookmark_ref, is_lower_hex, is_repository_name};
use tonic::metadata::{Ascii, MetadataValue};
use tonic::transport::{Channel, Endpoint, Uri};
use tonic::{Request, Response, Status};

use crate::details::Sanitized;
use crate::error::{BoxError, Scrub, SyncError};
use crate::position::{Position, PositionBook};
use crate::retry::{BUDGET, Backoff, CertificateRefused, retryable};

mod attestations;
mod log;
mod objects;
mod refs;

pub use attestations::{AttestationBatches, AttestationQuery, NewAttestation, StoredAttestation};
pub use log::{Frame, Subscription};
pub use objects::{Confirmation, ObjectHold, ObjectState};
pub use refs::{RefList, RefUpdate, StoreRef, Updated};

/// How long one request may take, and how long connecting may. A store ends a
/// call after 30 s with an answer of its own, so this is a little longer, or
/// that answer and its `retry_after_ms` would never be read.
const CALL_TIMEOUT: Duration = Duration::from_secs(35);
/// The one object format (ADR 0128).
const OBJECT_FORMAT: u32 = 1;
/// The most bytes of answers one listing holds.
const MAX_LISTED_BYTES: usize = 256 << 20;

/// Counts one page of a listing into `held`, and refuses a listing whose
/// pages are too large together.
fn count_page(held: &mut usize, page: &impl prost::Message) -> Result<(), SyncError> {
    *held = held.saturating_add(page.encoded_len());
    if *held > MAX_LISTED_BYTES {
        return Err(SyncError::Protocol(
            "the store's listing is too large".to_owned(),
        ));
    }
    Ok(())
}

/// Where a store is and how it is verified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreRemote {
    /// Where it listens.
    pub url: RemoteUrl,
    /// The pinned fingerprint of its key; `None` trusts the OS's roots.
    pub pin: Option<String>,
}

/// A token together with the store it was given for. It is sent nowhere
/// else: keeping the URL and pin with the token, and not a remote's name,
/// means that renaming a remote or changing its URL cannot redirect it.
#[derive(Clone, Debug)]
pub struct Credential {
    /// The URL and pin the token was given for.
    pub remote: StoreRemote,
    /// The token.
    pub token: Token,
}

/// The limits a client keeps to: what the store advertises, and never more
/// than the protocol's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The largest object encoding.
    pub max_object_bytes: usize,
    /// The largest part, and the largest object sent whole.
    pub max_part_bytes: usize,
    /// The most object or attestation bytes in one request.
    pub max_batch_bytes: usize,
    /// The most entries in one `PutObjects`.
    pub max_batch_entries: usize,
    /// The most ids in one `CheckObjects`.
    pub max_check_ids: usize,
}

/// What `GetStoreInfo` said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreInfo {
    /// The store's version string.
    pub version: String,
    /// The limits this client keeps to.
    pub limits: Limits,
    /// The store's signing key, its `SubjectPublicKeyInfo`.
    pub signing_public_key: Vec<u8>,
    /// SHA-256 of `signing_public_key`, checked against it.
    pub signing_key_id: String,
}

/// A store repository as the store described it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepositoryInfo {
    /// Its id, 16 hex digits.
    pub id: String,
    /// Its name.
    pub name: String,
    /// The bookmark a clone checks out; empty for none.
    pub default_bookmark: String,
    /// Its epoch and highest operation sequence.
    pub position: Position,
    /// Its newest attestation sequence.
    pub attestation_sequence: u64,
}

struct Connection {
    channel: Sanitized,
    bearer: MetadataValue<Ascii>,
    token: Token,
    /// How long a call is retried with no progress.
    retry_budget: Duration,
}

impl Connection {
    fn scrub(&self) -> Scrub<'_> {
        Scrub {
            token: self.token.expose(),
        }
    }

    /// One request, with the token and a time limit.
    async fn attempt<Req, Res, Fut>(
        &self,
        message: Req,
        send: impl FnOnce(Sanitized, Request<Req>) -> Fut,
    ) -> Result<Res, Status>
    where
        Fut: Future<Output = Result<Response<Res>, Status>>,
    {
        let mut request = Request::new(message);
        request
            .metadata_mut()
            .insert("authorization", self.bearer.clone());
        match tokio::time::timeout(CALL_TIMEOUT, send(self.channel.clone(), request)).await {
            Ok(answer) => answer.map(Response::into_inner),
            Err(_) => Err(Status::deadline_exceeded(
                "the store did not answer in time",
            )),
        }
    }

    fn backoff(&self) -> Backoff {
        Backoff::within(self.retry_budget)
    }

    /// A request sent until it succeeds, is refused, or `backoff` is spent.
    /// `before` runs ahead of every attempt, and its value from the attempt
    /// that succeeded is returned with the answer.
    async fn retried<Req: Clone, Res, Fut, Noted>(
        &self,
        backoff: &mut Backoff,
        message: Req,
        send: impl Fn(Sanitized, Request<Req>) -> Fut,
        mut before: impl FnMut() -> Result<Noted, SyncError>,
    ) -> Result<(Noted, Res), SyncError>
    where
        Fut: Future<Output = Result<Response<Res>, Status>>,
    {
        loop {
            let noted = before()?;
            match self.attempt(message.clone(), &send).await {
                Ok(answer) => return Ok((noted, answer)),
                Err(status) => {
                    if !retryable(&status) || !backoff.wait(Some(&status)).await {
                        return Err(SyncError::from_status(&status, self.scrub()));
                    }
                }
            }
        }
    }

    async fn unary<Req: Clone, Res, Fut>(
        &self,
        message: Req,
        send: impl Fn(Sanitized, Request<Req>) -> Fut,
    ) -> Result<Res, SyncError>
    where
        Fut: Future<Output = Result<Response<Res>, Status>>,
    {
        let ((), answer) = self
            .retried(&mut self.backoff(), message, send, || Ok(()))
            .await?;
        Ok(answer)
    }
}

/// The `authorization` value for `token`, marked so that HTTP/2 does not put
/// it in its header table and logs do not show it.
fn bearer(token: &Token) -> Result<MetadataValue<Ascii>, SyncError> {
    let mut bearer: MetadataValue<Ascii> = format!("Bearer {}", token.expose())
        .parse()
        .map_err(|_| SyncError::InvalidToken)?;
    bearer.set_sensitive(true);
    Ok(bearer)
}

async fn open_channel(remote: &StoreRemote, scrub: Scrub<'_>) -> Result<Channel, SyncError> {
    let url = remote.url.clone();
    let origin = url.origin();
    let connect_failed = |source: std::io::Error| SyncError::Connect {
        url: origin.clone(),
        source,
    };
    // Connect once here, so that a refused certificate is its own error
    // rather than a transport error from the first call.
    let first = tls_connect(&url, remote.pin.as_deref())
        .await
        .map_err(|error| match error {
            Ok(failure) => SyncError::tls(origin.clone(), &failure, scrub),
            Err(source) => connect_failed(source),
        })?;
    let first = Arc::new(Mutex::new(Some(first)));
    let pin = remote.pin.clone();
    let connector = tower::service_fn(move |_: Uri| {
        let first = first.lock().unwrap_or_else(PoisonError::into_inner).take();
        let (url, pin) = (url.clone(), pin.clone());
        async move {
            let stream = match first {
                Some(stream) => stream,
                None => tls_connect(&url, pin.as_deref())
                    .await
                    .map_err(|error| -> BoxError {
                        match error {
                            // A handshake that broke off for another reason
                            // may work next time.
                            Ok(TlsFailure::Handshake { reason }) => {
                                Box::new(std::io::Error::other(reason))
                            }
                            Ok(failure) => Box::new(CertificateRefused {
                                url: url.origin(),
                                failure,
                            }),
                            Err(error) => Box::new(error),
                        }
                    })?,
            };
            Ok::<_, BoxError>(hyper_util::rt::TokioIo::new(stream))
        }
    });
    let endpoint = Endpoint::from_shared(origin.clone())
        .map_err(|error| connect_failed(std::io::Error::other(error)))?
        .http2_keep_alive_interval(Duration::from_secs(30))
        .keep_alive_while_idle(true);
    tokio::time::timeout(CALL_TIMEOUT, endpoint.connect_with_connector(connector))
        .await
        .map_err(|_| connect_failed(std::io::ErrorKind::TimedOut.into()))?
        .map_err(|error| connect_failed(std::io::Error::other(error)))
}

/// A connection to one store.
#[derive(Clone)]
pub struct Store {
    connection: Arc<Connection>,
    info: Arc<StoreInfo>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl Store {
    /// Connects to `remote` with `credential`'s token and reads the store's
    /// limits. A token given for another URL or pin is refused before
    /// anything is sent, and the store is verified before the token is.
    pub async fn connect(
        remote: &StoreRemote,
        credential: &Credential,
    ) -> Result<Store, SyncError> {
        if credential.remote != *remote {
            return Err(SyncError::TokenNotForStore {
                url: remote.url.origin(),
            });
        }
        let token = credential.token.clone();
        if token.expose().is_empty() {
            return Err(SyncError::InvalidToken);
        }
        let bearer = bearer(&token)?;
        let channel = open_channel(
            remote,
            Scrub {
                token: token.expose(),
            },
        )
        .await?;
        let connection = Connection {
            channel: Sanitized(channel),
            bearer,
            token,
            retry_budget: BUDGET,
        };
        let info = store_info(&connection).await?;
        Ok(Store {
            connection: Arc::new(connection),
            info: Arc::new(info),
        })
    }

    /// The same connection, whose single-request calls, and the description of a repository,
    /// are given up after `budget` with no progress instead of 120 seconds. A caller with a
    /// time limit of its own sets this below it, and hears the store's answer rather than
    /// running out of time while the call is retried.
    #[must_use]
    pub fn with_retry_budget(self, budget: Duration) -> Store {
        let connection = Connection {
            channel: self.connection.channel.clone(),
            bearer: self.connection.bearer.clone(),
            token: self.connection.token.clone(),
            retry_budget: budget,
        };
        Store {
            connection: Arc::new(connection),
            info: self.info,
        }
    }

    /// What the store said of itself when the connection was made.
    pub fn info(&self) -> &StoreInfo {
        &self.info
    }

    /// Creates the repository `name`, or finds it when it already exists.
    pub async fn create_repository(
        &self,
        name: &str,
        default_bookmark: &str,
    ) -> Result<RepositoryInfo, SyncError> {
        if !is_repository_name(name) {
            return Err(SyncError::Invalid(format!(
                "{name:?} is not a repository name"
            )));
        }
        let request = v1::CreateRepositoryRequest {
            name: name.to_owned(),
            object_format: OBJECT_FORMAT,
            default_bookmark: default_bookmark.to_owned(),
        };
        let answer = self
            .connection
            .unary(request, |channel, request| async move {
                RepositoryServiceClient::new(channel)
                    .create_repository(request)
                    .await
            })
            .await?;
        let created = repository_info(answer.repository)?;
        if created.name != name {
            return Err(SyncError::WrongRepository {
                expected: name.to_owned(),
                got: created.name,
            });
        }
        Ok(created)
    }

    /// The repository with the id `id`, checked against the position
    /// `positions` has saved. A store that answers with another id is
    /// refused.
    pub async fn repository(
        &self,
        id: &str,
        positions: Arc<dyn PositionBook>,
    ) -> Result<Repository, SyncError> {
        let repository = Repository {
            store: self.clone(),
            id: id.to_owned(),
            positions,
        };
        repository.info().await?;
        Ok(repository)
    }
}

async fn store_info(connection: &Connection) -> Result<StoreInfo, SyncError> {
    let answer = connection
        .unary(v1::GetStoreInfoRequest {}, |channel, request| async move {
            RepositoryServiceClient::new(channel)
                .get_store_info(request)
                .await
        })
        .await?;
    if !answer.object_formats.contains(&OBJECT_FORMAT) {
        return Err(SyncError::Protocol(
            "the store does not serve object format 1".to_owned(),
        ));
    }
    let limit = |advertised: u32, protocol: usize, name: &str| match advertised {
        0 => Err(SyncError::Protocol(format!("the store's {name} is 0"))),
        advertised => Ok(usize::try_from(advertised).map_or(protocol, |n| n.min(protocol))),
    };
    let max_batch_bytes = limit(answer.max_batch_bytes, MAX_BATCH_BYTES, "max_batch_bytes")?;
    let limits = Limits {
        max_object_bytes: limit(answer.max_object_bytes, MAX_OBJECT, "max_object_bytes")?,
        max_part_bytes: limit(answer.max_part_bytes, MAX_PART, "max_part_bytes")?
            .min(max_batch_bytes),
        max_batch_bytes,
        max_batch_entries: limit(
            answer.max_batch_entries,
            MAX_BATCH_ENTRIES,
            "max_batch_entries",
        )?,
        max_check_ids: limit(answer.max_check_ids, MAX_CHECK_IDS, "max_check_ids")?,
    };
    if !answer.signing_public_key.is_empty()
        && hash_hex(&answer.signing_public_key) != answer.signing_key_id
    {
        return Err(SyncError::Protocol(
            "the store's signing_key_id is not the hash of its signing key".to_owned(),
        ));
    }
    Ok(StoreInfo {
        version: connection.scrub().text(&answer.version),
        limits,
        signing_key_id: connection.scrub().text(&answer.signing_key_id),
        signing_public_key: answer.signing_public_key,
    })
}

fn repository_info(repository: Option<v1::Repository>) -> Result<RepositoryInfo, SyncError> {
    let broken = |what: &str| SyncError::Protocol(format!("the repository answered {what}"));
    let repository = repository.ok_or_else(|| broken("is missing"))?;
    if !is_lower_hex(&repository.id, 16) {
        return Err(broken("has an id that is not 16 hex digits"));
    }
    if !is_repository_name(&repository.name) {
        return Err(broken("has a name no repository can have"));
    }
    if repository.object_format != OBJECT_FORMAT {
        return Err(broken("has another object format"));
    }
    if !repository.default_bookmark.is_empty() && !is_bookmark_ref(&repository.default_bookmark) {
        return Err(broken("has a default bookmark that is no bookmark name"));
    }
    Ok(RepositoryInfo {
        id: repository.id,
        name: repository.name,
        default_bookmark: repository.default_bookmark,
        position: Position {
            epoch: repository.epoch,
            sequence: repository.head_sequence,
        },
        attestation_sequence: repository.attestation_sequence,
    })
}

/// One repository of a store. Every answer that carries a position is
/// checked against the saved one before it is returned.
#[derive(Clone)]
pub struct Repository {
    store: Store,
    id: String,
    positions: Arc<dyn PositionBook>,
}

impl std::fmt::Debug for Repository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Repository")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Repository {
    /// The repository's id.
    pub fn id(&self) -> &str {
        &self.id
    }

    fn connection(&self) -> &Connection {
        &self.store.connection
    }

    pub(crate) fn limits(&self) -> Limits {
        self.store.info.limits
    }

    fn scrub(&self) -> Scrub<'_> {
        self.store.connection.scrub()
    }

    fn saved(&self) -> Result<Option<Position>, SyncError> {
        self.positions.saved().map_err(SyncError::Positions)
    }

    /// Believes an answer at `got` to a request sent while `sent` was saved.
    fn accept(&self, sent: Option<Position>, got: Position) -> Result<(), SyncError> {
        Position::check(sent, got)?;
        self.positions.advance(got).map_err(SyncError::Positions)
    }

    /// The repository as the store has it now.
    pub async fn info(&self) -> Result<RepositoryInfo, SyncError> {
        self.info_within(&mut self.connection().backoff()).await
    }

    async fn info_within(&self, backoff: &mut Backoff) -> Result<RepositoryInfo, SyncError> {
        let info = self.fetch_info(backoff).await?;
        self.positions
            .advance(info.position)
            .map_err(SyncError::Positions)?;
        Ok(info)
    }

    /// The repository as the store has it now, checked against the saved
    /// position, which is left as it is.
    async fn fetch_info(&self, backoff: &mut Backoff) -> Result<RepositoryInfo, SyncError> {
        let request = v1::GetRepositoryRequest {
            repository: self.id.clone(),
        };
        let (sent, answer) = self
            .connection()
            .retried(
                backoff,
                request,
                |channel, request| async move {
                    RepositoryServiceClient::new(channel)
                        .get_repository(request)
                        .await
                },
                || self.saved(),
            )
            .await?;
        let info = repository_info(answer.repository)?;
        if info.id != self.id {
            return Err(SyncError::WrongRepository {
                expected: self.id.clone(),
                got: info.id,
            });
        }
        Position::check(sent, info.position)?;
        Ok(info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_is_marked_sensitive() {
        let bearer = bearer(&Token::new("reef_secret")).expect("a header value");
        assert!(bearer.is_sensitive());
        assert!(!format!("{bearer:?}").contains("secret"));
    }
}
