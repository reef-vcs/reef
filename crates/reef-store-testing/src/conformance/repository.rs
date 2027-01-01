//! Cases about the repositories and the common rules: every RPC answers, every
//! server-raised reason is reachable, and writes retry.

use reef_api::store::auth::Scope;
use reef_api::store::v1;
use reef_objects::ObjectId;
use tonic::Status;

use crate::conformance::fixtures;
use crate::conformance::limits;
use crate::conformance::suite::{
    BAD_TOKEN, CaseError, Suite, ensure, expect_error, finish, need, ok,
};

/// What [`repository_references`] asks of a store. A store with no gRPC
/// listener runs the case over its own handlers.
#[tonic::async_trait]
pub trait Repositories: Sync {
    /// `CreateRepository` of `name`, in the default format.
    async fn create(&self, name: &str) -> Result<v1::CreateRepositoryResponse, Status>;
    /// `GetRepository` of `reference`.
    async fn get(&self, reference: &str) -> Result<v1::GetRepositoryResponse, Status>;
}

#[tonic::async_trait]
impl Repositories for Suite {
    async fn create(&self, name: &str) -> Result<v1::CreateRepositoryResponse, Status> {
        self.create_repository(&self.tokens.admin, name, 1, "")
            .await
    }

    async fn get(&self, reference: &str) -> Result<v1::GetRepositoryResponse, Status> {
        self.get_repository(&self.tokens.read, reference).await
    }
}

/// `GetRepository` reads its reference as a repository's id, then as a name,
/// and answers `NOT_FOUND` for text that is neither. `name` is 16 lowercase
/// hex digits no repository of the store has: a name that reads like an id.
pub async fn repository_references(store: &dyn Repositories, name: &str) -> Result<(), String> {
    references(store, name)
        .await
        .map_err(|error| error.to_string())
}

async fn references(store: &dyn Repositories, name: &str) -> Result<(), CaseError> {
    let first = need(
        ok(
            "CreateRepository of a name that reads like an id",
            store.create(name).await,
        )?
        .repository,
        "CreateRepository returned no repository",
    )?;
    // A repository named by another's id does not take that id from it.
    ok(
        "CreateRepository of a name that is another's id",
        store.create(&first.id).await,
    )?;
    for reference in [name, first.id.as_str()] {
        let found = ok(
            &format!("GetRepository of {reference}"),
            store.get(reference).await,
        )?;
        ensure(
            found.repository.as_ref().map(|found| &found.id) == Some(&first.id),
            format!("GetRepository of {reference} found {:?}", found.repository),
        )?;
    }
    for reference in ["", "Upper", "a//b", "nul\0byte"] {
        expect_error(
            &format!("GetRepository of {reference:?}"),
            store.get(reference).await,
            tonic::Code::NotFound,
            reef_api::v1::ErrorKind::NotFound,
            reef_api::error::REPOSITORY_NOT_FOUND,
        )?;
    }
    Ok(())
}

/// The request that makes `path` answer, with `repo` existing.
pub(crate) async fn invoke(
    suite: &Suite,
    token: &str,
    repo: &v1::Repository,
    path: &str,
) -> Result<(), Status> {
    let repository = repo.id.clone();
    match path {
        "/reef.store.v1.RepositoryService/GetStoreInfo" => {
            suite.get_store_info(token).await.map(|_| ())
        }
        "/reef.store.v1.RepositoryService/CreateRepository" => {
            let name = suite.repo_name(&format!(
                "rpc-{}",
                path[path.rfind('/').unwrap_or(0) + 1..].to_lowercase()
            ));
            suite
                .create_repository(token, &name, 1, "")
                .await
                .map(|_| ())
        }
        "/reef.store.v1.RepositoryService/GetRepository" => {
            suite.get_repository(token, &repository).await.map(|_| ())
        }
        "/reef.store.v1.ObjectService/CheckObjects" => suite
            .check_objects(token, &repository, Vec::new())
            .await
            .map(|_| ()),
        "/reef.store.v1.ObjectService/ConfirmObjects" => suite
            .confirm_objects(token, &repository, Vec::new())
            .await
            .map(|_| ()),
        "/reef.store.v1.ObjectService/PutObjects" => suite
            .put_objects(token, &repository, Vec::new(), Vec::new())
            .await
            .map(|_| ()),
        "/reef.store.v1.ObjectService/FetchObjects" => suite
            .fetch_objects(
                token,
                v1::FetchObjectsRequest {
                    repository,
                    ids: Vec::new(),
                    closure: 0,
                    path_prefixes: Vec::new(),
                    have_ids: Vec::new(),
                    resume_token: String::new(),
                },
            )
            .await
            .map(|_| ()),
        "/reef.store.v1.ObjectService/FetchCommits" => suite
            .fetch_commits(
                token,
                v1::FetchCommitsRequest {
                    repository,
                    want_ids: Vec::new(),
                    have_ids: Vec::new(),
                    resume_token: String::new(),
                },
            )
            .await
            .map(|_| ()),
        "/reef.store.v1.RefService/ListRefs" => suite
            .list_refs(
                token,
                v1::ListRefsRequest {
                    repository,
                    ..Default::default()
                },
            )
            .await
            .map(|_| ()),
        "/reef.store.v1.RefService/UpdateRefs" => suite
            .update_refs(
                token,
                v1::UpdateRefsRequest {
                    repository,
                    updates: vec![v1::RefUpdate {
                        r#ref: Some(v1::Ref {
                            name: Some(v1::r#ref::Name::Bookmark(format!(
                                "noop-{}",
                                suite.unique_hex()
                            ))),
                        }),
                        expected_commit_id: String::new(),
                        new_commit_id: String::new(),
                        visibility: 0,
                    }],
                    description: String::new(),
                    agent: String::new(),
                },
            )
            .await
            .map(|_| ()),
        "/reef.store.v1.LogService/ListStoreOperations" => suite
            .list_store_operations(
                token,
                v1::ListStoreOperationsRequest {
                    repository,
                    ..Default::default()
                },
            )
            .await
            .map(|_| ()),
        "/reef.store.v1.LogService/SubscribeStoreOperations" => suite
            .subscribe_store_operations(
                token,
                v1::SubscribeStoreOperationsRequest {
                    repository,
                    ..Default::default()
                },
            )
            .await
            .map(|_| ()),
        "/reef.store.v1.AttestationService/PutAttestations" => {
            let signer = fixtures::key(1);
            let (_, att) = fixtures::evidence_attestation(
                &signer,
                "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
                "rpc",
            );
            suite
                .put_attestations(
                    token,
                    v1::PutAttestationsRequest {
                        attestation_change_ids: Vec::new(),
                        repository,
                        attestations: vec![att],
                        change_ids: Vec::new(),
                    },
                )
                .await
                .map(|_| ())
        }
        "/reef.store.v1.AttestationService/ListAttestations" => suite
            .list_attestations(
                token,
                v1::ListAttestationsRequest {
                    repository,
                    ..Default::default()
                },
            )
            .await
            .map(|_| ()),
        other => Err(Status::unimplemented(format!(
            "the suite has no request for {other}"
        ))),
    }
}

/// `every_rpc_answers`: each RPC answers in its scope, refuses a
/// token below its scope with `PERMISSION_DENIED`, and refuses a bad token
/// with `STORE_TOKEN_INVALID`.
pub(crate) async fn every_rpc_answers(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("every-rpc", "").await?;
    let methods: Vec<&'static str> = reef_api::store_methods().collect();
    ensure(
        methods.len() == 14,
        format!("the schema has {} store methods, not 14", methods.len()),
    )?;
    for path in methods {
        let access = need(
            reef_api::store_access(path),
            format!("{path} has no access level"),
        )?;
        // A bad token.
        let status = match invoke(suite, BAD_TOKEN, &repo, path).await {
            Ok(()) => {
                return Err(CaseError::failed(format!("{path} answered a bad token")));
            }
            Err(status) => status,
        };
        let detail = expect_error(
            path,
            Err::<(), _>(status),
            tonic::Code::PermissionDenied,
            reef_api::v1::ErrorKind::PermissionDenied,
            reef_api::error::STORE_TOKEN_INVALID,
        )?;
        ensure(
            detail.metadata.get("state").map(String::as_str) == Some("unknown"),
            format!("{path}: STORE_TOKEN_INVALID state is {:?}", detail.metadata),
        )?;
        // Each scope below the method's access, named here rather than
        // asked of the store's own scope rule.
        let below: &[Scope] = match access {
            reef_api::v1::Access::Read => &[],
            reef_api::v1::Access::Write => &[Scope::Read],
            reef_api::v1::Access::Admin => &[Scope::Read, Scope::Write],
            reef_api::v1::Access::Unspecified => {
                return Err(CaseError::failed(format!("{path} has no access level")));
            }
        };
        for &scope in below {
            let token = match scope {
                Scope::Read => &suite.tokens.read,
                Scope::Write => &suite.tokens.write,
                Scope::Admin => &suite.tokens.admin,
            };
            let status = match invoke(suite, token, &repo, path).await {
                Ok(()) => {
                    return Err(CaseError::failed(format!(
                        "{path} answered a {} token below its access",
                        scope.as_str()
                    )));
                }
                Err(status) => status,
            };
            let detail = expect_error(
                path,
                Err::<(), _>(status),
                tonic::Code::PermissionDenied,
                reef_api::v1::ErrorKind::PermissionDenied,
                "",
            )?;
            ensure(
                detail.metadata.get("method").map(String::as_str) == Some(path),
                format!(
                    "{path}: denial names method {:?}",
                    detail.metadata.get("method")
                ),
            )?;
            ensure(
                detail.metadata.get("scope").map(String::as_str) == Some(scope.as_str()),
                format!(
                    "{path}: denial names scope {:?}",
                    detail.metadata.get("scope")
                ),
            )?;
        }
        // The scope that covers it answers, and so do every higher scope.
        let covering = match access {
            reef_api::v1::Access::Read => Scope::Read,
            reef_api::v1::Access::Write => Scope::Write,
            reef_api::v1::Access::Admin => Scope::Admin,
            reef_api::v1::Access::Unspecified => {
                return Err(CaseError::failed(format!("{path} has no access level")));
            }
        };
        let above: &[Scope] = match access {
            reef_api::v1::Access::Read => &[Scope::Write, Scope::Admin],
            reef_api::v1::Access::Write => &[Scope::Admin],
            _ => &[],
        };
        for scope in std::iter::once(covering).chain(above.iter().copied()) {
            let token = match scope {
                Scope::Read => &suite.tokens.read,
                Scope::Write => &suite.tokens.write,
                Scope::Admin => &suite.tokens.admin,
            };
            ok(
                &format!("{path} with a {} token", scope.as_str()),
                invoke(suite, token, &repo, path).await,
            )?;
        }
    }
    // An unknown method under the store package is UNIMPLEMENTED with reason
    // UNKNOWN_METHOD before any handler. The ADR does not fix whether
    // authentication or method lookup comes first, so without a token either
    // UNKNOWN_METHOD or STORE_TOKEN_INVALID is accepted; with a valid token
    // it must be UNKNOWN_METHOD.
    let unknown = "/reef.store.v1.RepositoryService/NoSuchMethod";
    let status = match suite.call_unknown(unknown, "").await {
        Ok(()) => {
            return Err(CaseError::failed(
                "an unknown store method without a token succeeded",
            ));
        }
        Err(status) => status,
    };
    let detail = need(
        reef_api::error::detail(&status),
        "an unknown store method without a token: status carries no ErrorDetail",
    )?;
    let unknown_method = status.code() == tonic::Code::Unimplemented
        && detail.kind == i32::from(reef_api::v1::ErrorKind::Unsupported)
        && detail.reason == reef_api::error::UNKNOWN_METHOD;
    let token_invalid = status.code() == tonic::Code::PermissionDenied
        && detail.kind == i32::from(reef_api::v1::ErrorKind::PermissionDenied)
        && detail.reason == reef_api::error::STORE_TOKEN_INVALID;
    ensure(
        unknown_method || token_invalid,
        format!(
            "an unknown store method without a token answered code={:?} kind={:?} reason={:?}",
            status.code(),
            reef_api::v1::ErrorKind::try_from(detail.kind).ok(),
            detail.reason
        ),
    )?;
    if unknown_method {
        ensure(
            detail.metadata.get("method").map(String::as_str) == Some(unknown),
            format!(
                "UNKNOWN_METHOD metadata without a token: {:?}",
                detail.metadata
            ),
        )?;
    }
    let detail = expect_error(
        "an unknown store method with a valid token",
        suite.call_unknown(unknown, &suite.tokens.write).await,
        tonic::Code::Unimplemented,
        reef_api::v1::ErrorKind::Unsupported,
        reef_api::error::UNKNOWN_METHOD,
    )?;
    ensure(
        detail.metadata.get("method").map(String::as_str) == Some(unknown),
        format!("UNKNOWN_METHOD metadata: {:?}", detail.metadata),
    )?;
    Ok(())
}

/// `every_reason_is_reachable`: every server-raised reason of ADR 0127
/// decision 15 is provoked and checked for kind and metadata.
pub(crate) async fn every_reason_is_reachable(suite: &Suite) -> Result<(), CaseError> {
    let repo = suite.fresh_repo("reasons", "").await?;
    let write = &suite.tokens.write;
    let read = &suite.tokens.read;
    let admin = &suite.tokens.admin;
    let mut skips = Vec::new();
    // FORMAT_UNSUPPORTED.
    expect_error(
        "CreateRepository with a new name and another format",
        suite
            .create_repository(admin, &suite.repo_name("unsupported"), 2, "")
            .await,
        tonic::Code::Unimplemented,
        reef_api::v1::ErrorKind::Unsupported,
        reef_api::error::FORMAT_UNSUPPORTED,
    )?;
    // REPOSITORY_EXISTS.
    expect_error(
        "CreateRepository with an existing name and another format",
        suite.create_repository(admin, &repo.name, 2, "").await,
        tonic::Code::AlreadyExists,
        reef_api::v1::ErrorKind::AlreadyExists,
        reef_api::error::REPOSITORY_EXISTS,
    )?;
    // REPOSITORY_NOT_FOUND.
    expect_error(
        "GetRepository of an unknown name",
        suite
            .get_repository(read, &suite.repo_name("missing"))
            .await,
        tonic::Code::NotFound,
        reef_api::v1::ErrorKind::NotFound,
        reef_api::error::REPOSITORY_NOT_FOUND,
    )?;
    repository_references(suite, &suite.unique_hex()).await?;
    // OBJECT_INVALID.
    let detail = expect_error(
        "PutObjects with bytes that do not decode",
        suite
            .put_objects(write, &repo.id, vec![vec![0xff]], Vec::new())
            .await,
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reef_api::error::OBJECT_INVALID,
    )?;
    ensure(
        detail.metadata.contains_key("why")
            && (detail.metadata.contains_key("index") || detail.metadata.contains_key("id")),
        format!("OBJECT_INVALID metadata: {:?}", detail.metadata),
    )?;
    // OBJECT_TOO_LARGE.
    expect_error(
        "PutObjects with a part over 16 MiB",
        suite
            .put_objects(
                write,
                &repo.id,
                Vec::new(),
                vec![v1::ObjectPart {
                    id: vec![0u8; 32],
                    size: (limits::MAX_OBJECT_BYTES + 1) as u64,
                    offset: 0,
                    data: vec![0u8; 16],
                    complete: false,
                }],
            )
            .await,
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reef_api::error::OBJECT_TOO_LARGE,
    )?;
    // BATCH_TOO_LARGE.
    let too_many: Vec<Vec<u8>> = (0..=limits::MAX_BATCH_ENTRIES).map(|_| vec![1u8]).collect();
    expect_error(
        "PutObjects with too many entries",
        suite
            .put_objects(write, &repo.id, too_many, Vec::new())
            .await,
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reef_api::error::BATCH_TOO_LARGE,
    )?;
    // ATTESTATION_INVALID.
    let detail = expect_error(
        "PutAttestations with an invalid envelope",
        suite
            .put_attestations(
                write,
                v1::PutAttestationsRequest {
                    attestation_change_ids: Vec::new(),
                    repository: repo.id.clone(),
                    attestations: vec![v1::Attestation {
                        envelope: vec![0xff],
                        public_key: Vec::new(),
                        certificate: Vec::new(),
                        issuer_public_key: Vec::new(),
                        witnesses: Vec::new(),
                    }],
                    change_ids: Vec::new(),
                },
            )
            .await,
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reef_api::error::ATTESTATION_INVALID,
    )?;
    ensure(
        detail.metadata.contains_key("index") && detail.metadata.contains_key("why"),
        format!("ATTESTATION_INVALID metadata: {:?}", detail.metadata),
    )?;
    // INVALID_RESUME_TOKEN.
    expect_error(
        "FetchObjects with an unusable token",
        suite
            .fetch_objects(
                read,
                v1::FetchObjectsRequest {
                    repository: repo.id.clone(),
                    ids: Vec::new(),
                    closure: 0,
                    path_prefixes: Vec::new(),
                    have_ids: Vec::new(),
                    resume_token: "not-a-resume-token".to_owned(),
                },
            )
            .await
            .map(|_| ()),
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reef_api::error::INVALID_RESUME_TOKEN,
    )?;
    // A complete commit to move refs onto.
    let (commit_one, encoder_one) = fixtures::empty_commit(1);
    ok(
        "PutObjects of a complete commit",
        suite
            .put_objects(write, &repo.id, vec![encoder_one], Vec::new())
            .await,
    )?;
    let bookmark = |name: &str| v1::Ref {
        name: Some(v1::r#ref::Name::Bookmark(name.to_owned())),
    };
    ok(
        "UpdateRefs of the first bookmark",
        suite
            .update_refs(
                write,
                v1::UpdateRefsRequest {
                    repository: repo.id.clone(),
                    updates: vec![v1::RefUpdate {
                        r#ref: Some(bookmark("first")),
                        expected_commit_id: String::new(),
                        new_commit_id: commit_one.hex(),
                        visibility: 0,
                    }],
                    description: String::new(),
                    agent: String::new(),
                },
            )
            .await,
    )?;
    // REF_MOVED.
    let (commit_two, encoder_two) = fixtures::empty_commit(2);
    ok(
        "PutObjects of a second commit",
        suite
            .put_objects(write, &repo.id, vec![encoder_two], Vec::new())
            .await,
    )?;
    let detail = expect_error(
        "UpdateRefs with a failed expectation",
        suite
            .update_refs(
                write,
                v1::UpdateRefsRequest {
                    repository: repo.id.clone(),
                    updates: vec![v1::RefUpdate {
                        r#ref: Some(bookmark("first")),
                        expected_commit_id: String::new(),
                        new_commit_id: commit_two.hex(),
                        visibility: 0,
                    }],
                    description: String::new(),
                    agent: String::new(),
                },
            )
            .await,
        tonic::Code::FailedPrecondition,
        reef_api::v1::ErrorKind::Conflict,
        reef_api::error::REF_MOVED,
    )?;
    ensure(
        detail.metadata.contains_key("moved")
            && detail.metadata.get("moved_count").map(String::as_str) == Some("1"),
        format!("REF_MOVED metadata: {:?}", detail.metadata),
    )?;
    // OBJECTS_MISSING.
    let missing_tree = ObjectId::of(b"no such tree");
    let (missing_commit, missing_encoding) =
        fixtures::commit(vec![ObjectId::ROOT_COMMIT], missing_tree, [3u8; 16]);
    ok(
        "PutObjects of a commit whose tree is missing",
        suite
            .put_objects(write, &repo.id, vec![missing_encoding], Vec::new())
            .await,
    )?;
    let detail = expect_error(
        "UpdateRefs to a commit that is not COMPLETE",
        suite
            .update_refs(
                write,
                v1::UpdateRefsRequest {
                    repository: repo.id.clone(),
                    updates: vec![v1::RefUpdate {
                        r#ref: Some(bookmark("incomplete")),
                        expected_commit_id: String::new(),
                        new_commit_id: missing_commit.hex(),
                        visibility: 0,
                    }],
                    description: String::new(),
                    agent: String::new(),
                },
            )
            .await,
        tonic::Code::FailedPrecondition,
        reef_api::v1::ErrorKind::Conflict,
        reef_api::error::OBJECTS_MISSING,
    )?;
    ensure(
        detail.metadata.contains_key("missing")
            && detail.metadata.contains_key("missing_count")
            && detail.metadata.contains_key("invalid"),
        format!("OBJECTS_MISSING metadata: {:?}", detail.metadata),
    )?;
    // CHANGE_ID_MISMATCH.
    let (carried, carried_encoding) = fixtures::empty_commit(0xbb);
    ok(
        "PutObjects of a commit for CHANGE_ID_MISMATCH",
        suite
            .put_objects(write, &repo.id, vec![carried_encoding], Vec::new())
            .await,
    )?;
    let change_id = "aa".repeat(16);
    expect_error(
        "UpdateRefs of a change ref whose commit carries another change id",
        suite
            .update_refs(
                write,
                v1::UpdateRefsRequest {
                    repository: repo.id.clone(),
                    updates: vec![v1::RefUpdate {
                        r#ref: Some(v1::Ref {
                            name: Some(v1::r#ref::Name::ChangeId(change_id)),
                        }),
                        expected_commit_id: String::new(),
                        new_commit_id: carried.hex(),
                        visibility: 0,
                    }],
                    description: String::new(),
                    agent: String::new(),
                },
            )
            .await,
        tonic::Code::FailedPrecondition,
        reef_api::v1::ErrorKind::Conflict,
        reef_api::error::CHANGE_ID_MISMATCH,
    )?;
    // STORE_TOKEN_INVALID.
    let detail = expect_error(
        "GetStoreInfo with a bad token",
        suite.get_store_info(BAD_TOKEN).await,
        tonic::Code::PermissionDenied,
        reef_api::v1::ErrorKind::PermissionDenied,
        reef_api::error::STORE_TOKEN_INVALID,
    )?;
    ensure(
        detail.metadata.contains_key("state"),
        format!("STORE_TOKEN_INVALID metadata: {:?}", detail.metadata),
    )?;
    // INVALID_PAGE_TOKEN.
    expect_error(
        "ListRefs with a garbage page token",
        suite
            .list_refs(
                read,
                v1::ListRefsRequest {
                    repository: repo.id.clone(),
                    page_token: "garbage".to_owned(),
                    ..Default::default()
                },
            )
            .await,
        tonic::Code::InvalidArgument,
        reef_api::v1::ErrorKind::InvalidArgument,
        reef_api::error::INVALID_PAGE_TOKEN,
    )?;
    // STORE_RESTORED.
    let epoch = need(
        suite.get_store_info(read).await.ok().map(|info| info.epoch),
        "GetStoreInfo failed",
    )?;
    expect_error(
        "SubscribeStoreOperations with another epoch",
        suite
            .subscribe_store_operations(
                read,
                v1::SubscribeStoreOperationsRequest {
                    repository: repo.id.clone(),
                    after_sequence: Some(0),
                    change_ids: Vec::new(),
                    bookmarks: Vec::new(),
                    epoch: Some(epoch + 1),
                },
            )
            .await
            .map(|_| ()),
        tonic::Code::FailedPrecondition,
        reef_api::v1::ErrorKind::Conflict,
        reef_api::error::STORE_RESTORED,
    )?;
    // TOO_MANY_SUBSCRIPTIONS: open subscriptions until the store refuses.
    {
        let mut open = Vec::new();
        let mut found = false;
        for _ in 0..1024 {
            match suite
                .subscribe_store_operations(
                    read,
                    v1::SubscribeStoreOperationsRequest {
                        repository: repo.id.clone(),
                        after_sequence: None,
                        change_ids: Vec::new(),
                        bookmarks: Vec::new(),
                        epoch: None,
                    },
                )
                .await
            {
                Ok(stream) => open.push(stream),
                Err(status) => {
                    let detail = expect_error(
                        "SubscribeStoreOperations past the limit",
                        Err::<(), _>(status),
                        tonic::Code::Unavailable,
                        reef_api::v1::ErrorKind::Unavailable,
                        reef_api::error::TOO_MANY_SUBSCRIPTIONS,
                    )?;
                    // The subscription limit is store-wide, so another
                    // caller or a just-dropped stream may hold some of it
                    // while this case runs; the limit must be present, at
                    // least the subscriptions this case opened, and positive.
                    let limit = detail
                        .metadata
                        .get("limit")
                        .and_then(|value| value.parse::<usize>().ok());
                    ensure(
                        limit.is_some_and(|limit| limit >= open.len() && limit > 0),
                        format!(
                            "TOO_MANY_SUBSCRIPTIONS names limit {:?}, with {} subscriptions held",
                            detail.metadata.get("limit"),
                            open.len()
                        ),
                    )?;
                    found = true;
                    break;
                }
            }
        }
        ensure(
            found,
            "the store accepted 1,024 subscriptions without TOO_MANY_SUBSCRIPTIONS",
        )?;
        drop(open);
    }
    // The two hook-dependent reasons: BOOKMARK_PROTECTED and TOO_FAR_BEHIND.
    if let Ok(control) = suite.control() {
        if control.protect_bookmark(&repo.id, "protected") {
            expect_error(
                "UpdateRefs of a protected bookmark",
                suite
                    .update_refs(
                        write,
                        v1::UpdateRefsRequest {
                            repository: repo.id.clone(),
                            updates: vec![v1::RefUpdate {
                                r#ref: Some(bookmark("protected")),
                                expected_commit_id: String::new(),
                                new_commit_id: commit_one.hex(),
                                visibility: 0,
                            }],
                            description: String::new(),
                            agent: String::new(),
                        },
                    )
                    .await,
                tonic::Code::FailedPrecondition,
                reef_api::v1::ErrorKind::Conflict,
                reef_api::error::BOOKMARK_PROTECTED,
            )?;
        } else {
            skips.push("the store declined protect_bookmark".to_owned());
        }
        if control.seed_operations(
            &repo.id,
            u32::try_from(limits::MAX_BEHIND + 1).unwrap_or(u32::MAX),
        ) {
            expect_error(
                "SubscribeStoreOperations more than 10,000 operations behind",
                suite
                    .subscribe_store_operations(
                        read,
                        v1::SubscribeStoreOperationsRequest {
                            repository: repo.id.clone(),
                            after_sequence: Some(0),
                            change_ids: Vec::new(),
                            bookmarks: Vec::new(),
                            epoch: None,
                        },
                    )
                    .await
                    .map(|_| ()),
                tonic::Code::FailedPrecondition,
                reef_api::v1::ErrorKind::Conflict,
                reef_api::error::TOO_FAR_BEHIND,
            )?;
        } else {
            skips.push("the store declined seed_operations".to_owned());
        }
    } else {
        skips.push("the store offers no test control hooks".to_owned());
    }
    finish(&skips)
}

/// `writes_retry`: every write sent twice gives the same state and, for
/// `UpdateRefs`, one operation.
pub(crate) async fn writes_retry(suite: &Suite) -> Result<(), CaseError> {
    let admin = &suite.tokens.admin;
    let write = &suite.tokens.write;
    let read = &suite.tokens.read;
    let name = suite.repo_name("retry");
    let first = ok(
        "CreateRepository",
        suite.create_repository(admin, &name, 1, "main").await,
    )?;
    let repo = need(
        first.repository.clone(),
        "CreateRepository returned no repository",
    )?;
    ensure(
        first.operation.is_some(),
        "CreateRepository recorded no operation",
    )?;
    let second = ok(
        "CreateRepository again",
        suite.create_repository(admin, &name, 1, "main").await,
    )?;
    ensure(
        second.already_existed && second.operation.is_none(),
        "CreateRepository's repeat recorded an operation",
    )?;
    ensure(
        second.repository.as_ref().map(|r| r.id.clone()) == Some(repo.id.clone())
            && second.repository.as_ref().map(|r| r.head_sequence) == Some(repo.head_sequence),
        "CreateRepository's repeat moved the repository",
    )?;

    let (blob_id, blob_enc) = fixtures::blob(b"retry");
    let (tree_id, tree_enc) = fixtures::tree(vec![fixtures::file_entry("a", blob_id, false, 5)]);
    let (commit_id, commit_enc) = fixtures::commit(vec![ObjectId::ROOT_COMMIT], tree_id, [9u8; 16]);
    let objects = vec![blob_enc, tree_enc.clone(), commit_enc.clone()];
    let put_one = ok(
        "first PutObjects",
        suite
            .put_objects(write, &repo.id, objects.clone(), Vec::new())
            .await,
    )?;
    let put_two = ok(
        "second PutObjects",
        suite
            .put_objects(write, &repo.id, objects, Vec::new())
            .await,
    )?;
    ensure(
        put_one.ids == put_two.ids && put_one.states == put_two.states,
        "PutObjects twice gave different answers",
    )?;
    let states = ok(
        "CheckObjects after PutObjects",
        suite
            .check_objects(
                write,
                &repo.id,
                vec![
                    blob_id.as_bytes().to_vec(),
                    tree_id.as_bytes().to_vec(),
                    commit_id.as_bytes().to_vec(),
                ],
            )
            .await,
    )?
    .states;
    ensure(
        states
            .iter()
            .all(|state| *state == i32::from(v1::ObjectState::Complete)),
        format!("objects are not COMPLETE: {states:?}"),
    )?;
    let checked_one = ok(
        "CheckObjects once",
        suite
            .check_objects(write, &repo.id, vec![commit_id.as_bytes().to_vec()])
            .await,
    )?;
    let checked_two = ok(
        "CheckObjects again",
        suite
            .check_objects(write, &repo.id, vec![commit_id.as_bytes().to_vec()])
            .await,
    )?;
    ensure(
        checked_one.states == checked_two.states,
        "CheckObjects twice gave different states",
    )?;

    let update = v1::UpdateRefsRequest {
        repository: repo.id.clone(),
        updates: vec![v1::RefUpdate {
            r#ref: Some(v1::Ref {
                name: Some(v1::r#ref::Name::Bookmark("main".to_owned())),
            }),
            expected_commit_id: String::new(),
            new_commit_id: commit_id.hex(),
            visibility: 0,
        }],
        description: "retry".to_owned(),
        agent: String::new(),
    };
    let moved_one = ok(
        "first UpdateRefs",
        suite.update_refs(write, update.clone()).await,
    )?;
    ensure(
        moved_one.operation.is_some(),
        "the first UpdateRefs recorded no operation",
    )?;
    let moved_two = ok("second UpdateRefs", suite.update_refs(write, update).await)?;
    ensure(
        moved_two.operation.is_none() && moved_two.head_sequence == moved_one.head_sequence,
        "UpdateRefs' repeat recorded an operation",
    )?;
    let ops = ok(
        "ListStoreOperations",
        suite
            .list_store_operations(
                read,
                v1::ListStoreOperationsRequest {
                    repository: repo.id.clone(),
                    ..Default::default()
                },
            )
            .await,
    )?;
    let refs_ops = ops
        .operations
        .iter()
        .filter(|op| op.kind == i32::from(v1::StoreOperationKind::Refs))
        .count();
    ensure(
        refs_ops == 1,
        format!("{refs_ops} REFS operations recorded, not one"),
    )?;
    let listed = ok(
        "ListRefs",
        suite
            .list_refs(
                read,
                v1::ListRefsRequest {
                    repository: repo.id.clone(),
                    ..Default::default()
                },
            )
            .await,
    )?;
    ensure(
        listed.refs.len() == 1 && listed.refs[0].commit_id == commit_id.hex(),
        format!("refs after retry: {:?}", listed.refs),
    )?;

    // PutAttestations twice: one attestation, one sequence.
    let signer = fixtures::key(31);
    let (att_id, att) =
        fixtures::evidence_attestation(&signer, tree_hex_from(&tree_id).as_str(), "retry");
    let put = v1::PutAttestationsRequest {
        attestation_change_ids: Vec::new(),
        repository: repo.id.clone(),
        attestations: vec![att],
        change_ids: vec!["ab".repeat(16)],
    };
    let att_one = ok(
        "first PutAttestations",
        suite.put_attestations(write, put.clone()).await,
    )?;
    let att_two = ok(
        "second PutAttestations",
        suite.put_attestations(write, put).await,
    )?;
    ensure(
        att_one.stored.len() == 1 && att_two.stored.len() == 1,
        "PutAttestations answered the wrong count",
    )?;
    ensure(
        att_one.stored[0].id == att_id && att_one.stored[0].sequence == att_two.stored[0].sequence,
        "PutAttestations' repeat changed the sequence",
    )?;
    let listed = ok(
        "ListAttestations",
        suite
            .list_attestations(
                read,
                v1::ListAttestationsRequest {
                    repository: repo.id.clone(),
                    ..Default::default()
                },
            )
            .await,
    )?;
    ensure(
        listed.attestations.len() == 1
            && listed.attestations[0].sequence == att_one.stored[0].sequence,
        "ListAttestations after the repeat differs",
    )?;
    let after = need(
        suite.get_repository(read, &repo.id).await.ok(),
        "GetRepository failed",
    )?;
    let after_repo = need(after.repository, "GetRepository returned no repository")?;
    ensure(
        after_repo.head_sequence == moved_one.head_sequence
            && after_repo.attestation_sequence == att_one.stored[0].sequence,
        format!("the repeat moved the store's sequences: {after_repo:?}"),
    )?;
    Ok(())
}

/// A 40-hex tree id for an evidence claim: the first 20 bytes of the Reef
/// tree id in hex.
fn tree_hex_from(id: &ObjectId) -> String {
    id.hex()[..40].to_owned()
}
