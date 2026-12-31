# Store protocol

`reef.store.v1` is the daemon-to-store protocol of Phase 4: what a daemon, or another store, uses to synchronize a repository with a store (ADR 0127, R4.01). It covers objects, refs, attestations and the store's log, in 13 RPCs across five services. Everything a person or an agent asks of a repository (reads, proposals, landing, jobs, artifacts, identities, presence) stays `reef.api.v1`, which a store also serves for the methods that make sense without a working copy. "Store" here always means this synchronization server; the dependency stores of `reef.api.v1.StoreService` are another thing, and no service in this package is named `StoreService`.

This document restates the messages and rules apart from gRPC, for R6.02's specification. The protos are the API of record; their comments and this document say the same things, and the limits below are the values `GetStoreInfo` reports where it carries them, and the protocol states everywhere else.

## Package and versioning

- The package is `reef.store.v1`, generated into `reef_api::store::v1` beside `reef.api.v1`. Its five files are `repository.proto`, `objects.proto`, `refs.proto`, `attestations.proto` and `log.proto`.
- v1 only grows: nothing is removed, renumbered, renamed or moved; `buf breaking` with `FILE` rules runs on it. Its own `STORE_REVISION` starts at 1 and increases by one with every change; `STORE_DIGESTS` holds the blake3 of its descriptors without comments per revision.
- A client never refuses on a revision. It calls, and an unknown method answers `UNIMPLEMENTED`, reason `UNKNOWN_METHOD`.
- A v2 would be a new package served beside v1.
- The package has no SDK: `reef.store.v1` is generated into Rust only (ADR 0127 decision 1).

## Common rules

- **Transport.** gRPC over one TLS port, as the remote listener (ADR 0049): rustls on ring, no plaintext mode, ALPN `h2` and `http/1.1`. A client verifies the store by its SPKI pin when its remote has one, and by the OS roots and the URL's host otherwise. Server streaming only. gRPC compression `zstd` is offered on `ObjectService`; objects travel as their canonical encoding, never compressed inside the message.
- **Message size.** Every message fits tonic's default 4 MiB decode limit and neither side changes it. A request or frame carries at most 3 MiB (3,145,728 bytes) of object or attestation bytes, leaving room for ids, metadata and framing. The limit applies to the decompressed message.
- **Repository.** In every request, `repository` is the repository's 16-hex id or its name.
- **Ids.** Ids in `ObjectService` are 32 raw bytes, not hex: a `CheckObjects` call names up to 10,000 of them. Every other id in the package is lowercase hex, so it reads as in `reef.api.v1`: repository ids are 16 hex, change ids 32 hex, commit ids 64 hex.
- **Auth seam.** Every call carries `authorization: Bearer <credential>`. In R4.01 a credential is a store-issued token in `reef_<id>_<secret>` format with scope `read`, `write` or `admin`. Every method declares `(reef.api.v1.access)` and an `idempotency_level` of `NO_SIDE_EFFECTS` or `IDEMPOTENT`; the build fails for a `reef.store.v1` method missing either. R4.01's authorizer compares the token's scope with the method's access and nothing else. A store asks its authorizer twice: before it reads the request, and again about the whole store or the repository named, before it answers. A repository an authorizer hides from the caller is `REPOSITORY_NOT_FOUND`, as one that does not exist. A token whose scope is below the method's access is `PERMISSION_DENIED` with an empty reason and metadata `method`, `access` and `scope`. A missing, malformed, unknown, expired or revoked token is `PERMISSION_DENIED`, reason `STORE_TOKEN_INVALID`, with metadata `state` (`unknown`, `expired` or `revoked`). A path outside the Reef API packages is `PERMISSION_DENIED` with an empty reason and metadata `method`.
- **Errors.** As ADR 0029 decision 14: `google.rpc.Status` with one `reef.api.v1.ErrorDetail`, the nine `ErrorKind`s, and UPPER_SNAKE reasons documented on each RPC. The gRPC codes used here, with their `ErrorKind` and reasons: `NOT_FOUND` (`ErrorKind` `NOT_FOUND`; `REPOSITORY_NOT_FOUND`), `ALREADY_EXISTS` (`ALREADY_EXISTS`; `REPOSITORY_EXISTS`), `INVALID_ARGUMENT` (`INVALID_ARGUMENT`; `OBJECT_INVALID`, `OBJECT_TOO_LARGE`, `BATCH_TOO_LARGE`, `ATTESTATION_INVALID`, `INVALID_RESUME_TOKEN`, `REQUEST_ID_REUSED`, and the existing `INVALID_PAGE_TOKEN`), `FAILED_PRECONDITION` (`CONFLICT`; `OBJECTS_MISSING`, `REF_MOVED`, `CHANGE_ID_MISMATCH`, `STORE_RESTORED`, `TOO_FAR_BEHIND`, `BOOKMARK_PROTECTED`), `UNAVAILABLE` (`UNAVAILABLE`; `TOO_MANY_SUBSCRIPTIONS`), `UNIMPLEMENTED` (`UNSUPPORTED`; `FORMAT_UNSUPPORTED`, `NOT_IMPLEMENTED`, `UNKNOWN_METHOD`), and `PERMISSION_DENIED` (`PERMISSION_DENIED`; `STORE_TOKEN_INVALID`, and `ROLE_REQUIRED`, metadata `role` and, for a role on one repository, `repository`, from a store that keeps per-repository roles (R4.09)). `STORE_ROLLED_BACK` and `STORE_INCOMPLETE` are raised by a client, not a server. An object the store lacks is not an error: it is listed in `missing_ids` or answered `MISSING`.
- **Why a store is unavailable.** An `UNAVAILABLE` with an empty reason may carry metadata `cause`, and always carries `retry_after_ms`. `tokens_unread`: this replica has not read its tokens lately enough to judge one, so it refuses every call, before looking at the call's token, until a read works again. `not_owner`: this replica may not write, or show a position the bucket does not yet hold, because it cannot prove that its database owns the bucket. `repository_blocked`: the bucket holds another history at one of this repository's positions, and it stays refused until an operator resets it. `writes_waiting`: as many writes as the replica lets wait on its database at once already do, as when a synchronous standby has stopped answering ([0129](adr/0129-store-server.md) decision 8 and its amendments). A client retries each as any `UNAVAILABLE`.
- **Why a store is busy.** A `RESOURCE_EXHAUSTED` with an empty reason carries `limit`, naming the bound, and `retry_after_ms`. The reference server sends `calls_per_token` for a token's calls in flight and `writes_per_repository` for a repository's writes in flight ([0129](adr/0129-store-server.md) decision 13).
- **Retries.** A client retries `UNAVAILABLE`, `DEADLINE_EXCEEDED` and `RESOURCE_EXHAUSTED` from 100 ms, doubling with full jitter to 30 s, honouring `retry_after_ms` in the error's metadata, and nothing else. `CheckObjects`, `PutObjects`, `PutAttestations`, `CreateRepository` and `UpdateRefs` are idempotent; reads are `NO_SIDE_EFFECTS`. An interrupted upload resumes by `CheckObjects` and, for a large object, by a probe part; an interrupted download by its `resume_token`. `reef.api.v1.LandChange` retries only with a request id (below).

## Services and messages

### RepositoryService (`repository.proto`)

Three RPCs:

- `GetStoreInfo(GetStoreInfoRequest) -> GetStoreInfoResponse`: `ACCESS_READ`, `NO_SIDE_EFFECTS`.
- `CreateRepository(CreateRepositoryRequest) -> CreateRepositoryResponse`: `ACCESS_ADMIN`, `IDEMPOTENT`.
- `GetRepository(GetRepositoryRequest) -> GetRepositoryResponse`: `ACCESS_READ`, `NO_SIDE_EFFECTS`.

`GetStoreInfoRequest` has no fields. `GetStoreInfoResponse` reports:

| Field | Type | Value |
| --- | --- | --- |
| `store_revision` | `uint32` | `STORE_REVISION`, the store protocol revision served |
| `api_revision` | `uint32` | `API_REVISION`, the `reef.api.v1` revision served |
| `object_formats` | `repeated uint32` | `[1]`, the accepted object formats |
| `max_object_bytes` | `uint32` | 16,777,216 (16 MiB) |
| `max_batch_bytes` | `uint32` | 3,145,728 (3 MiB), object or attestation bytes per request or frame |
| `max_check_ids` | `uint32` | 10,000, the most ids in `CheckObjects` or `FetchObjects` |
| `version` | `string` | the server's release |
| `max_part_bytes` | `uint32` | 1,048,576 (1 MiB), the largest part and the largest object sent whole |
| `max_batch_entries` | `uint32` | 4,096, the most `objects` and `parts` together in `PutObjects` |
| `epoch` | `uint64` | the store's epoch, starting at 1 and raised by a restore |
| `signing_public_key` | `bytes` | DER SubjectPublicKeyInfo of the store's ed25519 signing key |
| `signing_key_id` | `string` | SHA-256 hex of `signing_public_key` |

`Repository` has `id` (16 hex, assigned by the store), `name` (unique in the store), `object_format` (1), `created_at`, `head_sequence` (the store's highest operation sequence; 0 before the first), `attestation_sequence` (newest attestation sequence; 0 before the first), `epoch` (as `GetStoreInfo` reports it), and `default_bookmark` (the bookmark a clone checks out and a landing with no destination moves; empty for none; set at creation and never changed).

`CreateRepositoryRequest` has `name`, `object_format` (1) and `default_bookmark`. A name is one to four segments joined by `/`, each matching `[a-z0-9][a-z0-9._-]{0,62}`; a name that breaks the pattern or a `default_bookmark` that is not a bookmark name is `INVALID_ARGUMENT`. A repeat with an existing name and the same format returns that repository with `already_existed` set and no `operation`; another format is `ALREADY_EXISTS`, reason `REPOSITORY_EXISTS`. So is a name whose repository an authorizer hides from the caller, in either format and with nothing about the repository. An `object_format` other than 1 is `UNIMPLEMENTED`, reason `FORMAT_UNSUPPORTED`. `CreateRepositoryResponse` holds `repository`, `operation` (a `StoreOperation` of kind `REPOSITORY`, unset when `already_existed`) and `already_existed`.

`GetRepositoryRequest` holds `repository`; `GetRepositoryResponse` holds `repository`, whose `head_sequence` is the newest the store has recorded. An unknown repository is `NOT_FOUND`, reason `REPOSITORY_NOT_FOUND`; every RPC in the package except `GetStoreInfo` and `CreateRepository` returns that for an unknown repository.

### ObjectService (`objects.proto`)

Four RPCs:

- `CheckObjects(CheckObjectsRequest) -> CheckObjectsResponse`: `ACCESS_WRITE`, `IDEMPOTENT`.
- `PutObjects(PutObjectsRequest) -> PutObjectsResponse`: `ACCESS_WRITE`, `IDEMPOTENT`.
- `FetchObjects(FetchObjectsRequest) -> stream FetchObjectsResponse`: `ACCESS_READ`, `NO_SIDE_EFFECTS`.
- `FetchCommits(FetchCommitsRequest) -> stream FetchCommitsResponse`: `ACCESS_READ`, `NO_SIDE_EFFECTS`.

**Objects move by content.** An object on the wire is its canonical encoding (ADR 0128 decision 2) in a `bytes` field. The receiver computes the id, so a hostile peer cannot name one object and send another: no whole object travels beside a claimed id. The one exception is an object over 1 MiB (1,048,576 bytes), which only a tree or a commit can be: it travels as `ObjectPart`s of exactly 1 MiB (the last shorter), each naming the object's id, total `size` and `offset` for reassembly. The assembled bytes are hashed and must equal that id, or nothing of the object is kept. A daemon inserts only through its local cache's verifying insert. A store verifies the hash and decodes every object before storing it; a bad object is `INVALID_ARGUMENT`, reason `OBJECT_INVALID` (metadata `index` or `id`, and `why`), and refuses the whole call.

`ObjectState` is `OBJECT_STATE_UNSPECIFIED` (never sent), `OBJECT_STATE_MISSING` (not held), `OBJECT_STATE_PRESENT` (stored; something it references may not be), or `OBJECT_STATE_COMPLETE` (stored together with everything reachable from it along ADR 0128 decision 5's references, with each reference's kind checked as its position requires and each recorded size equal to the child's). An object that fails either check never becomes `COMPLETE`.

`ObjectPart` is `id` (32 bytes), `size` (1,048,577 to 16,777,216), `offset` (a multiple of 1,048,576), `data` (1,048,576 bytes except in the part ending at `size`), and `complete` (responses only: the store holds the assembled object `COMPLETE`). `PartResult` is `id`, `received` (bytes of the object the store holds for the caller), and `state` (set once `received == size`).

**`CheckObjects`.** `CheckObjectsRequest` holds `repository` and `ids` (at most 10,000, each 32 bytes). `CheckObjectsResponse` holds `states` (one per id, in request order) and `retained_until`. It is the have/want negotiation: a client asks about its roots first and stops descending at every `COMPLETE` answer. Object existence is per repository: it never reveals what another repository holds. More than 10,000 ids or an id that is not 32 bytes is `INVALID_ARGUMENT`.

**`PutObjects`.** `PutObjectsRequest` holds `repository`, `objects` (whole canonical encodings, each at most 1 MiB) and `parts` (of objects over 1 MiB, in offset order, each part's `data` at most 1 MiB). At most 4,096 entries and 3,145,728 bytes of object bytes together; more is `INVALID_ARGUMENT`, reason `BATCH_TOO_LARGE`. A whole object or a part's `data` over 1,048,576 bytes, or an object whose total size is over 16,777,216 bytes, is `INVALID_ARGUMENT`, reason `OBJECT_TOO_LARGE`. `PutObjectsResponse` holds `ids` (one per entry of `objects`, in order: the id the store computed), `states` (one per entry of `objects`), `parts` (one `PartResult` per entry of `parts`, in order) and `retained_until`.

The received bytes of a partial object belong to the caller's token in that repository: another token uploading the same object starts at 0 and cannot poison or observe the first token's upload. A part must start at the caller's `received`; one that does not is ignored, and its result's `received` says where to resume; an empty part at offset 0 is a probe. When the last byte arrives the store verifies and stores the object and the part's result carries its state. A client uploads children before parents and makes at most 8 calls at once.

Both `CheckObjects` and `PutObjects` answer `retained_until`: the store will not collect an object it reported present or accepted, nor the received bytes of a partial object, before that time, referenced or not, and the time is at least 24 hours ahead.

**`FetchObjects`.** `FetchObjectsRequest` holds `repository`, `ids` (at most 10,000, each 32 bytes), `closure`, `path_prefixes`, `have_ids` (at most 16 root trees the client holds with the same closure) and `resume_token`. `Closure` is `CLOSURE_UNSPECIFIED` (exactly the ids named), `CLOSURE_TREES` (each id is a root tree; every tree under it), or `CLOSURE_FILES` (also every chunk list, blob and symlink). `path_prefixes` are repository paths, `/` separated, limiting a closure to those paths and their ancestors' trees; empty means everything. The store skips a subtree whose id equals a `have_id`'s at the same path. The walk is depth first, a tree before its children, entries in tree order. More than 10,000 ids or more than 16 `have_ids` is `INVALID_ARGUMENT`.

A `FetchObjectsResponse` frame carries whole objects (`objects`, each at most 1 MiB and at most 3,145,728 bytes together, with `complete` one per object: whether the store holds it `COMPLETE`), or parts of one larger object in `parts` in offset order and nothing else, and that object's parts fill consecutive frames. Every frame carries `missing_ids`, an opaque `resume_token` and `done` (true on the last frame only). The same request with the token continues after the last frame received; an object whose parts were cut off is sent again whole. A token the store cannot use is `INVALID_ARGUMENT`, reason `INVALID_RESUME_TOKEN`, after which the client asks again for what it still lacks by id.

**`FetchCommits`.** `FetchCommitsRequest` holds `repository`, `want_ids` (at most 1,024), `have_ids` (at most 1,024 commits whose whole ancestry the client holds) and `resume_token`. More than 1,024 wants or haves is `INVALID_ARGUMENT`. The store streams every commit that is an ancestor of a want and not of a have, parents first, ordered by (generation, id), where generation is the longest path from the root. A have the store does not know is ignored and reported. `FetchCommitsResponse` holds `commits` (each at most 1 MiB, at most 3,145,728 bytes together, with `complete`), `missing_ids` (wants the store lacks), `unknown_have_ids` (first frame only), `resume_token`, `done`, and `parts` for a commit over 1 MiB. A token the store cannot use is `INVALID_ARGUMENT`, reason `INVALID_RESUME_TOKEN`. Before a client imports refs it checks locally that every ancestor of every new target is held and that a change ref's commit carries that change id; a failure is `STORE_INCOMPLETE` (metadata `ref`, `missing`) and nothing is imported.

### RefService and the store operation (`refs.proto`)

Two RPCs:

- `ListRefs(ListRefsRequest) -> ListRefsResponse`: `ACCESS_READ`, `NO_SIDE_EFFECTS`.
- `UpdateRefs(UpdateRefsRequest) -> UpdateRefsResponse`: `ACCESS_WRITE`, `IDEMPOTENT`.

A ref is a bookmark name or a change id, and its target is one commit id. `Ref` is a `oneof name { string bookmark = 1; string change_id = 2; }`; `change_id` is 32 hex. `Visibility` is `VISIBILITY_UNSPECIFIED` (`SHARED` on create, unchanged on update; bookmarks are always `SHARED`), `VISIBILITY_SHARED`, or `VISIBILITY_PRIVATE` (R4.08's drafts; R4.01 stores and returns it, R4.08 and R4.09 enforce who reads a private ref). `RefState` holds `ref`, `commit_id` (64 hex), `visibility`, `owner_identity_id` and `owner_token_id` (empty until R4.09 links tokens), and `updated_sequence` (the sequence of the store operation that last moved it). `RefUpdate` holds `ref`, `expected_commit_id` (empty: the ref must not exist), `new_commit_id` (empty: delete) and `visibility`. `RefChange` holds `ref`, `old_commit_id`, `new_commit_id` and `visibility`.

Bookmark names under `reef/push/` are reserved. A push larger than a quota anchors what it has uploaded with bookmarks there, and its last `UpdateRefs` moves the real bookmark and deletes them ([0129](adr/0129-store-server.md) decision 10). A store gives the prefix no meaning, a client pushes no bookmark of its own under it, and an import ignores it.

**`ListRefs`.** `ListRefsRequest` holds `repository`, `bookmarks` and `change_ids` (ORed; with both empty, every ref), `page_size` (0 means 100; more than 1,000 means 1,000; a page is not cut by size beyond the message limit) and `page_token`. `ListRefsResponse` holds `refs`, `head_sequence`, `next_page_token` (empty on the last page) and `epoch`. A token that does not decode or was issued for other filters is `INVALID_ARGUMENT`, reason `INVALID_PAGE_TOKEN`; a negative `page_size` is `INVALID_ARGUMENT`.

**`UpdateRefs`.** `UpdateRefsRequest` holds `repository`, `updates` (1 to 1,000, at most one per ref), `description` (at most 1,024 bytes) and `agent` (the `reef-agent` value declared, at most 256 bytes of visible ASCII). It applies the updates atomically and records one store operation of kind `REFS`, whose `ref_changes` include every update that moves a ref and every change ref update that names a visibility, even one the ref already has. `UpdateRefsResponse` holds `operation` (unset when nothing changed), `head_sequence` and `epoch`.

The store refuses the call with:

- `FAILED_PRECONDITION`, reason `REF_MOVED` (metadata `moved`, the first 20 refs and their current targets, and `moved_count`), when an expectation fails.
- `FAILED_PRECONDITION`, reason `OBJECTS_MISSING` (metadata `missing`, the first 20 absent ids in hex, `missing_count`, and `invalid`, the first 20 present objects that failed the kind or size check), when a new commit is not `COMPLETE`. Because the metadata is in an HTTP/2 trailer, both lists stop at 20.
- `FAILED_PRECONDITION`, reason `CHANGE_ID_MISMATCH`, when a change ref's commit carries another change id.
- `FAILED_PRECONDITION`, reason `BOOKMARK_PROTECTED`, when the bookmark is one only landing moves.

An update whose every ref already holds (each is at its new commit with the visibility asked for, `UNSPECIFIED` matching any) succeeds and records nothing, so a retry after a lost response succeeds and a retry that lost to another writer reports `REF_MOVED` truthfully. No update, more than 1,000, a repeated ref, or a limit broken is `INVALID_ARGUMENT`. Because a ref never names an incomplete closure and objects precede refs, R4.18's "no dangling blob reference" is a property of the protocol.

**The store operation.** `StoreOperationKind` is `STORE_OPERATION_KIND_UNSPECIFIED` (a kind this reader does not know), `STORE_OPERATION_KIND_REPOSITORY` (created), `STORE_OPERATION_KIND_REFS` (`UpdateRefs`), `STORE_OPERATION_KIND_TRANSITION` (a lifecycle transition: attribute `reef.lifecycle`, no ref change), or `STORE_OPERATION_KIND_LAND` (a landing: attributes `reef.lifecycle` and `reef.landing`, with ref changes). `StoreOperation` holds `id` (64 hex, opaque, assigned by the store), `repository_id`, `sequence` (from 1), `kind`, `recorded_at`, `description`, `identity_id` (empty until R4.09 links tokens), `token_id` (empty when the caller is not a token), `agent`, `ref_changes` (the refs it changed, in order) and `attributes`. The attributes are the constants a daemon already writes: `reef.lifecycle` holds a lifecycle record as compact JSON and `reef.landing` holds a landing's id.

`StoreOperation` and `StoreOperationKind` are in `refs.proto` because `log.proto` imports `refs.proto`: an `UpdateRefsResponse` carries a `StoreOperation`, and a `StoreOperation`'s `RefChange` carries a `Ref` from `refs.proto`, so protobuf's no-import-cycles rule puts both in `refs.proto` instead of `log.proto`, where the ADR 0127 sketch groups them. They are otherwise unchanged.

### LogService (`log.proto`)

Two RPCs:

- `ListStoreOperations(ListStoreOperationsRequest) -> ListStoreOperationsResponse`: `ACCESS_READ`, `NO_SIDE_EFFECTS`.
- `SubscribeStoreOperations(SubscribeStoreOperationsRequest) -> stream SubscribeStoreOperationsResponse`: `ACCESS_READ`, `NO_SIDE_EFFECTS`.

A store repository has one linear log of store operations. jj operations do not move; the store has its own log, and a daemon's jj operation log stays local and authoritative. A fetch writes the store's bookmarks into the view's remote bookmarks for that remote and records `reef.store-operation` (the sequence); a push is `UpdateRefs` followed by the same import. Once a change has a ref on a store, the store's transitions are its record and the daemon's rows mirror them; a change with no ref there stays the daemon's.

**`ListStoreOperations`.** `ListStoreOperationsRequest` holds `repository`, `after_sequence` (0: from the first), `page_size` (0 means 100; more than 1,000 means 1,000) and `page_token`. A page is also cut at 3,145,728 bytes of its operations' encodings, and holds at least one while any remain, so that it fits a message whatever the writes were. `ListStoreOperationsResponse` holds `operations`, `next_page_token`, `head_sequence` and `epoch`, the last two read with the page (revision 2). `head_sequence` means what it means in a subscription frame: everything up to it was listed, on this page or an earlier one, or left out on purpose. A page that names a next one reaches no further than the operation before that next page's first; a store's last page reaches the repository's `head_sequence` as the store read it. A page may lag the head `GetRepository` answers, but not the cursor it was asked from: its `head_sequence` is at least `after_sequence` and that of any earlier page. A reader that needs every operation up to a head it knows compares the last page's `head_sequence` with it, and treats 0, from a store without the field, as not reaching it. A page token that does not decode or was issued for another cursor is `INVALID_ARGUMENT`, reason `INVALID_PAGE_TOKEN`; a negative `page_size` is `INVALID_ARGUMENT`.

**`SubscribeStoreOperations`.** `SubscribeStoreOperationsRequest` holds `repository`, `after_sequence` (optional; unset starts at the head), `change_ids` and `bookmarks` (ORed; both empty: everything), and `epoch` (optional; set with `after_sequence`, and another epoch is `FAILED_PRECONDITION`, reason `STORE_RESTORED`; `epoch` without `after_sequence` is `INVALID_ARGUMENT`). Filters apply on the server.

`SubscribeStoreOperationsResponse` is a frame: `operations` (at most 1,000 operations and 1 MiB), `head_sequence` (everything up to it was sent or filtered out, which is the cursor), `attestation_sequence` (the repository's newest attestation sequence), `live` (whether the frame was sent live) and `epoch`. An empty frame is a keepalive every 15 s; backpressure is pull; more than 10,000 operations behind is `FAILED_PRECONDITION`, reason `TOO_FAR_BEHIND`, and the reader then calls `ListRefs`. A reader may see gaps in `sequence` where an operation touched only refs it cannot see. The subscription limit is the store's, not a reader's: when the store holds its limit of open subscriptions, a new subscription gets `UNAVAILABLE`, reason `TOO_MANY_SUBSCRIPTIONS`, with metadata `limit` (the store's limit; MemoryStore defaults to 64).

**The epoch.** The store's `epoch` starts at 1 and increases by one whenever the store is restored from a backup. `GetStoreInfo`, `Repository`, `ListRefsResponse`, `UpdateRefsResponse` and every subscription frame carry it. A subscription whose `epoch` is set and differs from the store's is `STORE_RESTORED`. A daemon remembers per store repository the epoch and the highest `head_sequence` it has accepted, and checks every response that carries them before importing anything: a lower epoch, or the same epoch with a lower `head_sequence`, is refused client-side as `STORE_ROLLED_BACK`. A higher epoch is `STORE_RESTORED`; the daemon logs it at `warn`, imports nothing, and clears `on_store`. On either, the follower stops until an operator runs `reef repo store-reset` (`RepositoryService.ResetStorePosition`).

### AttestationService (`attestations.proto`)

Two RPCs:

- `PutAttestations(PutAttestationsRequest) -> PutAttestationsResponse`: `ACCESS_WRITE`, `IDEMPOTENT`.
- `ListAttestations(ListAttestationsRequest) -> ListAttestationsResponse`: `ACCESS_READ`, `NO_SIDE_EFFECTS`.

Evidence, provenance and certificates move as attestations: the canonical envelope, by value, with what verifies it and who witnessed it. Nothing is re-signed, re-encoded or summarized, so the SHA-256 id and the signature are the same on every store. An attestation records no store operation; the subscription reports the attestation sequence instead. Artifact bytes stay `reef.api.v1.ArtifactService` and are not Reef objects.

`Witness` holds `envelope` (the `urn:reef-vcs:witness:v1` predicate's canonical DSSE envelope, at most 4,096 bytes) and `public_key` (DER SubjectPublicKeyInfo of its signer). The witness predicate is an in-toto Statement v1 with one subject `{"name": "attestation", "digest": {"sha256": <attestation id>}}`, predicate type `urn:reef-vcs:witness:v1`, and predicate `{"witnessedOn": <ADR 0055 decision 2's timestamp>, "witness": {"kind": "reef-daemon" | "reef-store", "keyId": <SHA-256 hex of the signer's SPKI>}}`, in a DSSE envelope with one ed25519 signature. A witness's `keyId` and the envelope signature's `keyid` must both equal SHA-256 of the SPKI sent; trust is decided on the key id the verifier computed, never on a claimed one.

`Attestation` holds `envelope` (ADR 0055's canonical DSSE envelope, at most 65,536 bytes), `public_key` (DER SubjectPublicKeyInfo of the signer), `certificate` (what binds the key: a daemon's canonical envelope, or a Sigstore bundle; empty when uncertified), `issuer_public_key` (DER SubjectPublicKeyInfo of the certificate's signer; empty when there is no certificate), and `witnesses` (at most 16 stored per attestation; at most 4 in a response: `witness_key_ids`' first, then the earliest stored). `StoredAttestation` holds `attestation`, `id` (SHA-256 hex of the envelope; a client that lists computes it itself and ignores a differing id), `sequence` (new when a put adds to the attestation: its certificate, a witness or a change id), `added_at` (the store's receipt time) and `change_ids` it is linked to. `SubjectDigest` holds `key` (`gitTree`, `reefTree`, `gitCommit`, `reefCommit` or `sha256`) and `hex` (lowercase).

**`PutAttestations`.** `PutAttestationsRequest` holds `repository`, `attestations` (1 to 50; more than 50 or more than 3 MiB of their bytes fields together is `INVALID_ARGUMENT`, reason `BATCH_TOO_LARGE`; an empty call is `INVALID_ARGUMENT` with an empty reason) and `change_ids` (links for every attestation in the call, each 32 lowercase hex digits; any other value is `INVALID_ARGUMENT` with an empty reason). It is all or nothing. The store checks each attestation with `reef-evidence` as ADR 0055 decision 7 defines "valid" (envelope, key, signature, payload, then the certificate against the issuer key sent, then each witness) and decides no trust. A daemon's certificate is stored and listed in canonical form, which may differ from the bytes sent; a Sigstore bundle has no canonical form and is stored as sent, and one with a key repeated in one object, or nested more than 32 levels deep, is `ATTESTATION_INVALID` with `why` `certificate`. A certificate over 65,536 bytes in canonical form is `ATTESTATION_INVALID` with `why` `size`. It refuses a witness whose subject is not the attestation's id, whose signature does not verify under the key sent, whose `witness.keyId` is not SHA-256 of the SPKI sent, or whose envelope's `keyid` differs from it, with `INVALID_ARGUMENT`, reason `ATTESTATION_INVALID` (metadata `index`, `witness`, `why`). It keeps at most one witness per key id and at most 16 per attestation; a 17th key is `ATTESTATION_INVALID` with `why` `witnesses`. It keeps at most 64 change ids per attestation, counted after the call's are merged with the stored ones, duplicates once: a call that would pass that is `ATTESTATION_INVALID` with `why` `change_ids`, and one that adds no new id to a full attestation succeeds. An `issuer_public_key` with no certificate is `ATTESTATION_INVALID` with `why` `certificate`, since nothing checks it. An envelope over 65,536 bytes as sent, or in canonical form, which is the form stored and listed, is `ATTESTATION_INVALID` with `why` `size`. A refused call stores nothing. It stamps `added_at` and a per-repository `sequence`. `PutAttestationsResponse` holds `stored`, one per attestation in request order. It is an acknowledgement: each entry holds `id`, `sequence`, `added_at` and `change_ids` and leaves `attestation` unset, so that its size does not depend on what earlier calls stored. Each `id` is the SHA-256 of the envelope's canonical form, whatever form was sent. So a client sends the canonical form, compares each `id` with the SHA-256 of what it sent, and lists by `ids` for the stored attestation.

**What a later put adds.** A put that brings a certificate for an attestation held without one, a witness under a key id it does not hold, or a change id it is not linked to adds it and gives the attestation a new `sequence`: one per attestation per call, whatever it adds and however many of the call's entries name it, so the repository's `attestation_sequence` advances by one for it. A call that adds nothing to an attestation changes nothing about it, however often it is repeated: the same `sequence`, and the same acknowledgement. A reader that lists `after_sequence` the last sequence it has therefore sees every addition.

**The one thing a successful put may not keep** is a second witness statement under a key id. A witness under a key id the attestation already has a witness under, from an earlier call, an earlier entry or the same one, is checked like any other and then skipped, without an error, also when it states something else: the first is kept. Only the holder of that key can make such a statement, but any writer who holds a later one can put it first: the key's own daemon then gets a success, and its earlier statement is dropped without a word. That can cost a verdict, since evidence is judged at its earliest trusted witness and the earlier one can no longer be added. A refusal would instead stop every push of a daemon that was restored from a backup and witnessed again.

**One certificate.** An attestation keeps the first certificate it is sent. A later entry with another certificate or issuer key for it, in a later call or in the same one, refuses the whole call with `ATTESTATION_INVALID`, `why` `certificate_held` (metadata `index`). The same certificate again is not refused (a daemon's is compared in canonical form, a Sigstore bundle as JSON), and neither is an entry with no certificate. On `certificate_held` a client sends the attestation again without its certificate, which adds its witnesses and change ids, then lists it by `ids` and checks whether it trusts the certificate that is held. Any writer may have sent that one, since the store decides no trust: a reader treats an attestation whose certificate comes from an issuer it does not trust as uncertified, and goes on with the rest of the listing.

**`ListAttestations`.** `ListAttestationsRequest` holds `repository`, `subjects`, `predicate_types`, `change_ids`, `ids`, `after_sequence`, `page_size` (0 means 100; more than 1,000 means 1,000; a page is also cut at 3,145,728 bytes of its encoded attestations, change ids and witnesses included, and holds at least one while any remain), `page_token` and `witness_key_ids` (witnesses under these key ids are returned first in each response attestation, at most 4). `ListAttestationsResponse` holds `attestations` in sequence order and `next_page_token` (empty on the last page). A put between two pages moves what it adds to after every earlier sequence, so a later page may list an attestation again, and none is missed. A page token that does not decode or was issued for other filters is `INVALID_ARGUMENT`, reason `INVALID_PAGE_TOKEN`; a negative `page_size` is `INVALID_ARGUMENT`.

## `reef.api.v1` additions at revision 79

The store serves `reef.api.v1` for the calls that make sense on it, and two additive fields and one RPC serve R4.11 and R4.03:

- `LandChangeRequest.request_id = 8`: empty, or 16 to 64 characters of `[A-Za-z0-9_-]`. A server keeps, for each (caller, `request_id`), the request's repository, its `workspace` and `revision` as given, the commit `revision` resolved to, and the landing the call returned, for 24 hours. A later call with the same caller and id, the same repository, `workspace` and `revision`, and an `expected_commit_id` that is empty or that commit, returns that landing (and its stack) in its current state and does nothing else; any other reuse is `INVALID_ARGUMENT`, reason `REQUEST_ID_REUSED`. The retry's `revision` is compared as given and never resolved again, because `@` names a new working-copy commit once its change lands. The caller is the token id on a store and through a daemon's remote listener, `web:<session id>` through the web listener, and empty on a daemon's socket. The daemon honours the field before it judges, queues or snapshots anything, holding a lock on the (caller, `request_id`) pair for the whole call; the rows are `landing_requests` (migration `0056`). A malformed `request_id` (not empty and not 16 to 64 characters of `[A-Za-z0-9_-]`) is `INVALID_ARGUMENT` with metadata `field` `request_id`. `LandChange` gains no `idempotency_level` (`buf breaking`'s `FILE` category includes `RPC_SAME_IDEMPOTENCY_LEVEL`), so a client retries it only with a request id. See [landing](landing.md#repeating-a-landing-request).
- `Landing.receipt = 29`: a DSSE envelope over the landing, signed by the store's key, empty for a landing a daemon ran. Its predicate is R4.11's.
- `RepositoryService.ResetStorePosition(ResetStorePositionRequest) -> ResetStorePositionResponse`: `ACCESS_ADMIN`, socket only, answering `UNIMPLEMENTED`, reason `NOT_IMPLEMENTED`, until R4.03's PR 11. `ResetStorePositionRequest` holds `repo` (by id or path) and `remote` (the `store_remotes` name; empty for `"origin"`). `ResetStorePositionResponse` holds `epoch` (the store's epoch accepted as the new baseline), `head_sequence` (`applied_sequence` is set to it) and `repushed_refs` (bookmarks and change ids pushed again, as given to `UpdateRefs`). Its errors are `NOT_FOUND`, reason `REPOSITORY_NOT_FOUND`, and `FAILED_PRECONDITION`, reason `NOT_FOLLOWING_A_STORE`, when the repository has no `store_remotes` row of that name.

## Limits

| Limit | Value | Where |
| --- | --- | --- |
| Message size (tonic default) | 4 MiB | every message |
| Object or attestation bytes per request or frame | 3,145,728 (3 MiB) | `max_batch_bytes`; `PutObjects`, `PutAttestations`, `FetchObjects`, `FetchCommits` |
| `ListAttestations` page | 3,145,728 bytes of encoded attestations, at least one | `ListAttestationsResponse.attestations` |
| Largest object encoding | 16,777,216 (16 MiB) | `max_object_bytes`; `PutObjects` |
| Largest part, and whole object | 1,048,576 (1 MiB) | `max_part_bytes`; `ObjectPart.data`, whole `objects` and `commits` |
| Ids per `CheckObjects` or `FetchObjects` | 10,000 | `max_check_ids` |
| `PutObjects` entries (`objects` and `parts` together) | 4,096 | `max_batch_entries` |
| `FetchCommits` wants and haves | 1,024 each | `FetchCommitsRequest` |
| `FetchObjects` haves | 16 | `have_ids` |
| `UpdateRefs` updates | 1 to 1,000 | `UpdateRefsRequest.updates` |
| `UpdateRefs` description | 1,024 bytes | `UpdateRefsRequest.description` |
| `reef-agent` value | 256 bytes of visible ASCII | `AGENT_METADATA`; `UpdateRefsRequest.agent` |
| `PutAttestations` attestations | 1 to 50 | `PutAttestationsRequest.attestations` |
| Attestation envelope | 65,536 bytes as sent and in canonical form | `Attestation.envelope` |
| Change ids per attestation | 64 | `StoredAttestation.change_ids` |
| Witness envelope | 4,096 bytes | `Witness.envelope` |
| Witnesses stored per attestation | 16 | `Attestation.witnesses` |
| Witnesses in a response | 4 | `Attestation.witnesses` |
| List page size | 0 means 100; at most 1,000 | `ListRefs`, `ListStoreOperations`, `ListAttestations` |
| `ListStoreOperations` page | 3,145,728 bytes of operations, at least one | `ListStoreOperationsResponse.operations` |
| Subscription frame | 1,000 operations and 1 MiB | `SubscribeStoreOperationsResponse.operations` |
| Subscription keepalive | 15 s | empty frame |
| Subscription behind limit | 10,000 | `TOO_FAR_BEHIND` |
| Open subscriptions per store | the store's own (MemoryStore defaults to 64), in `TOO_MANY_SUBSCRIPTIONS`' `limit` metadata | `SubscribeStoreOperations` |
| `REF_MOVED` and `OBJECTS_MISSING` metadata | first 20 entries | `UpdateRefs` errors |
| Landings request row retention | 24 hours | `landing_requests` |
| Object `retained_until` floor | at least 24 hours ahead | `CheckObjects`, `PutObjects` |
| Store repository name | 1 to 4 segments, each `[a-z0-9][a-z0-9._-]{0,62}` | `CreateRepository` |
