//! The one way from a request to a repository: it asks the authorizer, and
//! what reads or writes a repository takes the [`Granted`] that only this
//! module makes (ADR 0129 decision 12).

use reef_api::store::auth::{AuthError, Caller, Resource};
use reef_api::v1::Access;
use reef_store_core::errors::repository_not_found;
use tonic::Status;

use super::{Replica, database};
use crate::db::repos::{self, Repository};

/// A repository the authorizer let this caller use.
pub(crate) struct Granted(Repository);

impl Granted {
    pub(crate) fn repository(&self) -> &Repository {
        &self.0
    }
}

/// The access level `method` declares. A method the table lacks is refused by
/// every scope.
fn declared(method: &str) -> Access {
    reef_api::store_access(method).unwrap_or(Access::Unspecified)
}

impl Replica {
    /// Refuses a call on the store as a whole that the authorizer refuses.
    pub(super) fn on_store(&self, caller: &Caller, method: &str) -> Result<(), Status> {
        self.authorizer
            .allow(caller, Resource::Store, declared(method), method)
            .map_err(|error| error.status())
    }

    /// `found`, if the authorizer lets `caller` have `access` to it.
    pub(super) fn grant(
        &self,
        found: Repository,
        caller: &Caller,
        access: Access,
        method: &str,
    ) -> Result<Granted, AuthError> {
        let id = found.id.to_string();
        self.authorizer
            .allow(caller, Resource::Repository(&id), access, method)?;
        Ok(Granted(found))
    }

    /// The repository `reference` names, for a call of `method`. One the
    /// caller may not know of answers as one that does not exist, after the
    /// same read of the database.
    pub(super) async fn repository(
        &self,
        caller: &Caller,
        reference: &str,
        method: &str,
    ) -> Result<Granted, Status> {
        let found = self.pool.in_time(async {
            let client = self.pool.get().await?;
            let found = repos::named(&*client, reference).await;
            client.answered();
            found
        });
        let found = found
            .await
            .map_err(database)?
            .ok_or_else(|| repository_not_found(reference))?;
        self.grant(found, caller, declared(method), method)
            .map_err(|error| match error {
                AuthError::Hidden => repository_not_found(reference),
                error => error.status(),
            })
    }
}
