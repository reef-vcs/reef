//! The rules of `CreateRepository` (ADR 0127 decision 5): the request's
//! checks, what an existing name answers, and the operation a new repository
//! begins with.

use std::collections::BTreeMap;

use reef_api::store::auth::Caller;
use reef_api::store::v1;
use tonic::Status;

use crate::errors::{failure, invalid_argument};
use crate::log::{CHAIN_START, op_chain};
use crate::names::{hex_of, is_bookmark_ref, is_repository_name};

/// The checks that need no storage, before anything is looked up.
pub fn validate_create(request: &v1::CreateRepositoryRequest) -> Result<(), Status> {
    if !is_repository_name(&request.name) {
        return Err(invalid_argument(
            "",
            "name is not one to four [a-z0-9][a-z0-9._-]{0,62} segments joined by /",
            BTreeMap::new(),
        ));
    }
    if !request.default_bookmark.is_empty() && !is_bookmark_ref(&request.default_bookmark) {
        return Err(invalid_argument(
            "",
            "default_bookmark is not a bookmark name",
            BTreeMap::new(),
        ));
    }
    Ok(())
}

/// What a validated request does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Create {
    /// The name already has a repository of this format, which answers it.
    Existing,
    /// The name is free.
    New,
}

/// Judges a request against `existing`, the object format of the repository
/// that holds its name. The name is looked up first, so an existing name with
/// an unsupported format answers `REPOSITORY_EXISTS`, not
/// `FORMAT_UNSUPPORTED`.
pub fn decide_create(
    existing: Option<u32>,
    request: &v1::CreateRepositoryRequest,
) -> Result<Create, Status> {
    match existing {
        Some(format) if format == request.object_format => Ok(Create::Existing),
        Some(format) => Err(exists(
            &request.name,
            format!(
                "repository {} already exists with object format {format}",
                request.name
            ),
        )),
        None if request.object_format != 1 => Err(failure(
            tonic::Code::Unimplemented,
            reef_api::v1::ErrorKind::Unsupported,
            reef_api::error::FORMAT_UNSUPPORTED,
            format!("object format {} is not supported", request.object_format),
            BTreeMap::from([(
                "object_format".to_owned(),
                request.object_format.to_string(),
            )]),
        )),
        None => Ok(Create::New),
    }
}

/// `REPOSITORY_EXISTS` for a name whose repository the caller may not know
/// of: it says that the name is taken and nothing else (R4.02, ADR 0129).
pub fn name_taken(name: &str) -> Status {
    exists(name, format!("repository {name} already exists"))
}

fn exists(name: &str, message: String) -> Status {
    failure(
        tonic::Code::AlreadyExists,
        reef_api::v1::ErrorKind::AlreadyExists,
        reef_api::error::REPOSITORY_EXISTS,
        message,
        BTreeMap::from([("name".to_owned(), name.to_owned())]),
    )
}

/// A new repository's operation at sequence 1, its id set, and the log's
/// chain at it.
pub fn create_operation(
    repository_id: &str,
    recorded_at: prost_types::Timestamp,
    caller: &Caller,
) -> (v1::StoreOperation, [u8; 32]) {
    let mut operation = v1::StoreOperation {
        id: String::new(),
        repository_id: repository_id.to_owned(),
        sequence: 1,
        kind: v1::StoreOperationKind::Repository.into(),
        recorded_at: Some(recorded_at),
        description: String::new(),
        identity_id: caller.identity_id.clone().unwrap_or_default(),
        token_id: caller.token_id.clone(),
        agent: String::new(),
        ref_changes: Vec::new(),
        attributes: BTreeMap::new(),
    };
    let chain = op_chain(&CHAIN_START, &operation);
    operation.id = hex_of(&chain);
    (operation, chain)
}

#[cfg(test)]
mod tests {
    use reef_api::store::auth::Scope;

    use super::*;

    fn request(object_format: u32) -> v1::CreateRepositoryRequest {
        v1::CreateRepositoryRequest {
            name: "a/b".to_owned(),
            object_format,
            default_bookmark: String::new(),
        }
    }

    #[test]
    fn a_new_repositorys_operation_names_its_creator() {
        let create = |identity: Option<&str>| {
            let caller = Caller {
                token_id: "tok".to_owned(),
                identity_id: identity.map(str::to_owned),
                scope: Scope::Write,
            };
            create_operation(
                "0123456789abcdef",
                prost_types::Timestamp::default(),
                &caller,
            )
            .0
        };
        // The id is the chain over the bytes, which without an identity are as
        // they were before the operation could carry one.
        assert_eq!(
            create(None).id,
            "43a3237e30db6e53d918702f587a22a15e9344aeb19b0266dceb695bd908f7d5"
        );
        assert_eq!(create(Some("id-a")).identity_id, "id-a");
    }

    #[test]
    fn a_taken_name_is_judged_before_the_format() {
        let reason = |found, format| {
            let status = decide_create(found, &request(format)).expect_err("refused");
            reef_api::error::detail(&status).expect("detail").reason
        };
        assert_eq!(
            decide_create(Some(1), &request(1)).unwrap(),
            Create::Existing
        );
        assert_eq!(decide_create(None, &request(1)).unwrap(), Create::New);
        assert_eq!(reason(Some(1), 2), reef_api::error::REPOSITORY_EXISTS);
        assert_eq!(reason(None, 2), reef_api::error::FORMAT_UNSUPPORTED);
    }
}
