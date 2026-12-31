//! Asking the authorizer about a repository. The storage functions take a
//! [`Granted`], which only this module makes, so a handler that did not ask
//! does not compile.

use reef_api::store::auth::{AuthError, Caller, Resource};
use reef_api::v1::Access;
use reef_store_core::errors::{check_reference, repository_not_found};
use tonic::Status;

use crate::memory::{Data, Shared};

/// A repository the authorizer let this caller use.
pub(crate) struct Granted(String);

impl Granted {
    /// The repository's id.
    pub(crate) fn id(&self) -> &str {
        &self.0
    }
}

impl Shared {
    /// Asks about `resource` for a call of `method`.
    pub(crate) fn allow(
        &self,
        caller: &Caller,
        resource: Resource<'_>,
        method: &str,
    ) -> Result<(), AuthError> {
        // A method missing from the access table is refused by every scope.
        let access = reef_api::store_access(method).unwrap_or(Access::Unspecified);
        self.authorizer.allow(caller, resource, access, method)
    }

    /// Repository `id`, if the authorizer lets `caller` have `access` to it.
    pub(crate) fn grant(
        &self,
        caller: &Caller,
        id: &str,
        access: Access,
        method: &str,
    ) -> Result<Granted, AuthError> {
        self.authorizer
            .allow(caller, Resource::Repository(id), access, method)?;
        Ok(Granted(id.to_owned()))
    }

    /// The repository `reference` names, for a call of `method`. One the
    /// caller may not know of answers as one that does not exist.
    pub(crate) fn repository(
        &self,
        data: &Data,
        caller: &Caller,
        reference: &str,
        method: &str,
    ) -> Result<Granted, Status> {
        check_reference(reference)?;
        let id = data
            .repo_id(reference)
            .ok_or_else(|| repository_not_found(reference))?;
        let access = reef_api::store_access(method).unwrap_or(Access::Unspecified);
        self.grant(caller, &id, access, method)
            .map_err(|error| match error {
                AuthError::Hidden => repository_not_found(reference),
                error => error.status(),
            })
    }
}
