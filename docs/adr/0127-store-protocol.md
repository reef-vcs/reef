# 0127. Store protocol

- Status: accepted
- Date: 2026-12-24
- Ticket: R4.01
- Amends: [0029](0029-daemon-api-v1.md) (decision 1: the daemon-to-store protocol is a second package in `reef-api`, with its own revision; decision 7: object ids are `bytes` in one service; `LandChangeRequest.request_id` and `Landing.receipt` added to `reef.api.v1`), [0036](0036-operation-log-subscriptions.md) and [0038](0038-subscription-broker.md) (on a store a position is a sequence number, not a frontier), [0055](0055-evidence-object-format.md) (a fifth predicate type, `urn:reef-vcs:witness:v1`), [0057](0057-operator-identities-and-session-keys.md) (decision 2: the authority key also signs witness statements, one per attestation row when the row is added; decision 6: a row is judged at its witness time, computed at each judgement from its stored witnesses and the keys' current status), [0063](0063-change-lifecycle.md) (the consequence "per daemon until a store reconciles": the store's record wins for a change that has a ref on it), [0064](0064-landing-service-local.md) (a landing request is deduplicated by its request id)
- Amended by: [0129](0129-store-server.md) (decision 13: epochs are per repository; decision 15: the subscription limit is per serving process, with `bound` and `cause` metadata; decision 10: an operation id is the log's hash chain)

The companion record is [0128](0128-reef-object-backend.md), Reef object backend (R4.03), which defines the object bytes this protocol moves.

## Context

Phase 4's store is "a store server anyone can host" (`docs/dev-phases.md:273-311`). R4.01 is "Protobuf services for objects, changes, evidence, subscriptions, and landing between a daemon and a store. Versioned and documented", and every later Phase 4 ticket builds on it: the server (R4.02), the backend's remote (R4.03), lazy fetch (R4.04), publishing (R4.07), drafts (R4.08), auth (R4.09, R4.10), landing (R4.11), federation (R4.12), the hosted UI (R4.13), backup (R4.18) and the load test (R4.19).

What exists constrains it:

- [0029](0029-daemon-api-v1.md) decision 1 named the daemon's package `reef.api.v1` "api, not daemon" because "R4.01's store serves the same services". The R2.01 brief adds that "the store's own daemon-to-store protocol gets its own package then" (`docs/dev-tickets/phase-2/R2.01-core-protobuf-schema.md:29`). No document names that package or its versioning. `reef-api`'s build generates the access table and digests from one file list, `V1` (`crates/reef-api/build.rs:18`), while `buf.yaml`'s module is the whole `crates/reef-api/proto` directory with `FILE` breaking rules, so a new package there is linted and breaking-checked with no configuration change.
- `reef.api.v1` already has the landing, lifecycle, executor, evidence and artifact calls (`LandingService`, `ChangeService.TransitionChange`, `ExecutorService`, `EvidenceService`, `ArtifactService`), and [0059](0059-executor-protocol.md) wrote the executor protocol apart from gRPC "so a store (R4.11) … can restate" it. `LandChangeRequest` has no request id (`crates/reef-api/proto/reef/api/v1/landing.proto:639-656`) and `LandChange` declares no `idempotency_level` (`landing.proto:104-106`).
- `reef.api.v1.StoreService` already means dependency stores ([0022](0022-shared-dependency-stores.md)). "Store" has two meanings in the tree.
- A daemon's operation log is jj's, in the repository, and authoritative there ([0003](0003-sqlite-for-daemon-metadata.md)). A jj view holds commit ids, workspaces' working-copy commits and remote views (`jj-core-0.47.0/src/op_store.rs:175-194`), which are one machine's state.
- Evidence, provenance records and session-key certificates are DSSE envelopes with SHA-256 ids, verified by `reef-evidence`, which links no jj-lib or gRPC "so … the Phase 4 store read[s] the format without the client" ([0055](0055-evidence-object-format.md), [0057](0057-operator-identities-and-session-keys.md), [0058](0058-provenance-records.md)). Four predicate types exist: evidence, the two session-key types and provenance (`crates/reef-evidence/src/lib.rs:66`, `session.rs:52`, `:407`, `provenance.rs:51`). [0057](0057-operator-identities-and-session-keys.md) decision 6 judges a key "at the evidence row's `added_at`, when a trusted clock first saw it", and decision 4 gives session keys 1 hour by default, so evidence that reaches a second machine hours after it was signed reads `EXPIRED` there unless the first witness's time travels with it.
- The server listens as the remote listener does: one TLS port, rustls on ring, tokens `reef_<id>_<secret>` stored as `blake3(secret)` ([0049](0049-remote-listener.md)).
- No server or client sets a message size (no `max_decoding_message_size` in `crates/`), so tonic's 4 MiB decode limit applies in both directions (`tonic-0.14.9/src/codec/mod.rs:125`).
- Repository ids are local to one daemon (`docs/dev-tickets/phase-3/R3.04-provenance-records.md:128`).

## Decision

1. **Package `reef.store.v1`, in `reef-api`, beside `reef.api.v1`; the store serves both.** The protos are `crates/reef-api/proto/reef/store/v1/{repository,objects,refs,attestations,log}.proto`, generated into `reef_api::store::v1` by the same codegen, `protox` and `tonic-prost-build` in `build.rs` ([0029](0029-daemon-api-v1.md) decision 18), whose file list `V1` gains a `STORE_V1` beside it, so the access table ([0029](0029-daemon-api-v1.md) decision 16) and the descriptor digests (decision 17) cover the package. `reef.store.v1` is what a daemon, or another store, uses to synchronize a repository: objects, refs, attestations and the store's log. Everything a person or an agent asks of a repository (reads, proposals, landing, jobs, artifacts, identities, presence) stays `reef.api.v1`, which a store serves for the methods that make sense without a working copy and answers `UNIMPLEMENTED`, reason `NOT_IMPLEMENTED`, for the rest ([0029](0029-daemon-api-v1.md) decision 2's device). Which of them each ticket implements on the store is that ticket's; the rule is that no `reef.store.v1` RPC restates a `reef.api.v1` one. No service in the package is named `StoreService`, and the package's documentation says "store" only in this sense; `reef.api.v1.StoreService` keeps the dependency sense. The SDK generators ([0054](0054-sdks.md)) list `reef/api/v1` and two frozen v0 files (`sdk/python/codegen/generate.py:34-35`), so `reef.store.v1` has no SDK.
2. **Versioning: v1 only grows, with its own revision.** [0029](0029-daemon-api-v1.md) decision 17 applies to the package: nothing is removed, renumbered, renamed or moved, `buf breaking` with `FILE` rules runs on it, and decision 5's lint rules and the review checklist apply. `reef_api::STORE_REVISION` starts at 1 and increases by one with every change to the package, and `STORE_DIGESTS` holds the blake3 of its descriptors per revision, checked by the same test as `API_DIGESTS`. It is apart from `API_REVISION` for [0059](0059-executor-protocol.md) decision 8's reason: `API_REVISION` is at 78 (`crates/reef-api/src/lib.rs:49`) and moves with changes that mean nothing to a store. `GetStoreInfo` reports the store's `store_revision`, its `api_revision`, its `epoch` (decision 13), the object formats it accepts (decision 5), its signing key (decision 11) and its limits. A client never refuses on a revision: it calls, and an unknown method answers `UNIMPLEMENTED`, reason `UNKNOWN_METHOD`, as [0029](0029-daemon-api-v1.md) decision 4 has it. A v2 would be a new package served beside v1.
3. **Transport: gRPC over one TLS port, as [0049](0049-remote-listener.md) decisions 1, 3 and 4.** rustls on ring, no plaintext mode, ALPN `h2` and `http/1.1`. A client verifies the store by the SPKI pin when its remote has one and by the OS's roots and the URL's host otherwise, with the TLS configuration `reef-client` already builds for a pin or the roots (`client_config`, `crates/reef-client/src/remote.rs:311`). Streaming is server-side only ([0029](0029-daemon-api-v1.md) decision 13), which this protocol keeps although no browser speaks it, because unary writes retry and resume without connection state (decision 12). Every message fits tonic's default 4 MiB decode limit, and neither side changes it: a request or frame carries at most 3 MiB (3,145,728 bytes) of object or attestation bytes, which leaves 1 MiB for ids, metadata and framing (decisions 7, 8 and 11). gRPC compression `zstd` is offered on `ObjectService`; objects travel as their canonical encoding, never compressed inside the message, and the limit applies to the decompressed message.
4. **The auth seam is a caller and two traits; roles are R4.09's.** Every call carries `authorization: Bearer <credential>`. In R4.01 a credential is a store-issued token in [0049](0049-remote-listener.md) decision 5's format with a scope `read`, `write` or `admin` (`admin` is new: a store has no socket, so it must serve ADMIN methods, which [0049](0049-remote-listener.md) decision 6 forbids a daemon to). Every method declares `(reef.api.v1.access)` and an `idempotency_level` of `NO_SIDE_EFFECTS` or `IDEMPOTENT`, and the build fails for a `reef.store.v1` method missing either ([0029](0029-daemon-api-v1.md) decision 16). The server resolves the credential through `Authenticator::authenticate(&str) -> Caller { token_id, identity_id, scope }` and asks `Authorizer::allow(&Caller, repository_id, Access, method)` before the handler runs, in an interceptor that strips the header and puts `Caller` in the request's extensions, as the remote gate does (`crates/reef-daemon/src/remote/gate.rs:437-450`; its scope comparison is `:328-345`). The two traits and `Caller` live in `reef_api::store::auth`, so R4.02's server takes them without the client's dependencies. R4.01's `Authorizer` compares the scope with the method's access and nothing else. R4.09 replaces it with per-repository roles and links tokens to operator identities; R4.10 adds issuance. Neither changes a message. Per-object rules that need the decoded request (`BOOKMARK_PROTECTED`, a private change's owner) are checked in handlers, as [0049](0049-remote-listener.md) decision 7 does.
5. **A repository on a store has an id, a name and an object format.** `CreateRepository` (ADMIN) assigns a 16-hex id ([0029](0029-daemon-api-v1.md) decision 7) and takes a name unique in the store, `[a-z0-9][a-z0-9._-]{0,62}` segments joined by `/`, at most 4. A repeat with an existing name and the same format returns that repository with `already_existed` set; another format is `REPOSITORY_EXISTS`. `repository` in every request is the id or the name. `default_bookmark` is set at creation and never changes: it is the bookmark a clone checks out and the destination a landing on the store moves when none is named, the store's meaning of `reef.api.v1`'s "empty for `trunk()`'s bookmark" (`crates/reef-api/proto/reef/api/v1/landing.proto:476`); empty means a clone checks out the root commit and a landing must name its destination. `object_format` is 1 (0128's format); a store refuses any other (`FORMAT_UNSUPPORTED`). A daemon's own repository id stays local; it records which store repository a local one follows (0128 decision 12). This is the store-wide repository id that [0058](0058-provenance-records.md)'s brief left to publishing.
6. **Objects move by content, and a whole object never travels beside an id.** An object on the wire is its canonical encoding (0128 decision 2) in a `bytes` field. The receiver computes the id, so a hostile peer cannot name one object and send another: there is no claimed id to believe. The one exception is an object over 1 MiB (1,048,576 bytes), which only a tree or a commit can be (0128 decision 2): it travels as `ObjectPart`s of exactly 1 MiB (the last shorter), each naming the object's id, its total `size` and the part's `offset`, so the receiver can reassemble it; the id is a key for reassembly, and the assembled bytes are hashed and must equal it, or nothing of the object is kept. A daemon inserts only through the local cache's verifying insert (0128 decision 8), and it accepts an object only when the id it computed was asked for, or, for a closure request, is referenced by an object accepted in the same call. `FetchCommits` sends parents first, so the client stages its stream in a temporary file under `.jj/repo/store/reef/` with an in-memory list of ids and parents (a full clone's commits do not fit in memory), and, at the end, keeps a commit only when it is a want or a parent of a kept commit; the rest are dropped before anything is inserted, the file is deleted, and an open deletes any such file a crash left. A store verifies the hash and decodes every object before it stores it (`OBJECT_INVALID`, the whole call refused, metadata `index` or `id`, and `why`). Ids in `ObjectService` are 32 raw bytes, not hex: a `CheckObjects` call names up to 10,000 of them. This departs from [0029](0029-daemon-api-v1.md) decision 7 for this one service; every other id in the package is lowercase hex, so it reads the same as in `reef.api.v1`.
7. **Upload is check, put, then refs; the store reports each object `MISSING`, `PRESENT` or `COMPLETE`.** `PRESENT` is stored; `COMPLETE` is stored together with everything reachable from it along 0128 decision 5's references, where each reference also has the kind its position requires (a commit's parents are commits and its trees are trees; a tree entry of type 1 or 2 names a blob or chunk list, type 3 a symlink, type 4 a tree; a chunk list's children are as 0128 decision 2 says) and each recorded size equals the child's (a file entry's `size`, a chunk list's `child_size`). An object that fails either check never becomes `COMPLETE`. The store holds each child when it decides, so the check costs it nothing extra. `CheckObjects` (at most 10,000 ids) answers one state per id, in request order. It is the have/want negotiation: a client asks about its roots first and stops descending at every `COMPLETE` answer, so a push of one changed file asks about one commit, the trees on that file's path and the file's chunks. `PutObjects` takes whole encodings of at most 1 MiB in `objects` and parts of larger ones in `parts`, at most 4,096 entries and 3 MiB of object bytes together (`BATCH_TOO_LARGE` otherwise), and answers each whole object's id and state, in order, and for each part the bytes of its object the store now holds (`received`). The received bytes of a partial object belong to the caller (the token) that sent them, in that repository: `received` is that caller's, and another caller uploading the same object starts at 0, so no caller can poison or observe another's upload. A part must start at the caller's `received`; one that does not is ignored, and its result's `received` tells the client where to resume; an empty part at offset 0 is a probe. When the last byte of an object arrives the store verifies and stores it, and the part's result carries its state. Both calls answer `retained_until`: the store will not collect an object it reported present or accepted, nor the received bytes of a partial object, before then, referenced or not, and the time is at least 24 hours ahead (R4.18's retention window is its floor; [0056](0056-evidence-artifact-store-and-retention.md) decision 5's `UPLOAD_GRACE` is the precedent). That closes the race between a client told "present" and the store's collector. A client uploads children before parents, so the store marks completeness as objects arrive, and makes at most 8 calls at once. Object existence is per repository: `CheckObjects` never reveals what another repository holds, whatever R4.02 deduplicates underneath. How the store computes completeness is R4.02's.
8. **Download is two server streams.** `FetchCommits { want_ids, have_ids }` streams every commit that is an ancestor of a want and not of a have, parents first, ordered by (generation, id), where generation is the longest path from the root. A have is a commit whose whole ancestry the client holds (its remote-tracking heads); a have the store does not know is ignored and reported. There is one round, not git's negotiation, because a client records what this store gave it. `FetchObjects { ids, closure, path_prefixes, have_ids }` streams objects: with `CLOSURE_UNSPECIFIED` exactly the ids; with `CLOSURE_TREES` each id is a root tree and the stream carries every tree under it; with `CLOSURE_FILES` also every chunk list, blob and symlink. `path_prefixes` limit a closure to those repository paths and their ancestors' trees. `have_ids` are root trees the client holds the same closure of: the store skips a subtree whose id equals the have's at the same path. The walk is depth first, a tree before its children, entries in tree order. A frame carries whole objects of at most 1 MiB, at most 3 MiB of them, with a `complete` flag for each (the store's `COMPLETE` state for it); or it carries parts of one larger object, in offset order, and nothing else, and that object's parts fill consecutive frames. A frame also carries `missing_ids` for what the store lacks and an opaque `resume_token`; the same request with the token continues after the last frame received (an object whose parts were cut off is sent again whole), and a token the store cannot use is `INVALID_RESUME_TOKEN`, after which the client asks for what it still lacks by id. Commits are fetched whole and trees and files on demand because jj's index reads every commit reachable from a view (0128 decision 13). **Before a client imports refs it checks, locally, that every ancestor of every new target is held, along every parent, down to the root commit or to commits already indexed, and that a change ref's commit carries that change id**; a failure is `STORE_INCOMPLETE` (raised by the client, metadata `ref` and `missing`), and nothing is imported, so a store cannot make a repository unloadable by naming a commit it does not deliver.
9. **Changes and bookmarks are refs, moved by one compare-and-set call that records one store operation.** A ref is a bookmark name or a change id, and its target is one commit id; a divergent change or a conflicted bookmark cannot be pushed ([0063](0063-change-lifecycle.md) decision 6 refuses them as proposals already). A change ref also has a visibility, `SHARED` or `PRIVATE` (R4.08's drafts; R4.01 stores and returns it, and R4.08 and R4.09 enforce who reads a private one), and the identity that created it. `UpdateRefs` applies up to 1,000 updates atomically: each names the commit it expects (empty: the ref must not exist) and the new one (empty: delete). The store refuses the call when an expectation fails (`REF_MOVED`, metadata `moved` with the first 20 refs and their current targets, and `moved_count`), when a new commit is not `COMPLETE` (`OBJECTS_MISSING`, metadata `missing` with the first 20 absent ids in hex, `missing_count`, and `invalid` with the first 20 present objects that failed decision 7's kind or size check), when a change ref's commit carries another change id (`CHANGE_ID_MISMATCH`), or when the bookmark is one only landing moves (`BOOKMARK_PROTECTED`; which bookmarks are is R4.11's and R4.09's). This is what makes R4.18's "no dangling blob reference" a property of the protocol: a ref never names an incomplete closure, and objects precede refs. `ListRefs` pages them ([0029](0029-daemon-api-v1.md) decision 10).
10. **jj operations do not move; the store has its own log.** A store repository has one linear log of store operations: `sequence` from 1, a store-assigned opaque `id` of 64 hex, `kind` (`REFS`, `LAND`, `TRANSITION`, `REPOSITORY`), the caller, the ref changes with old and new commits, and string attributes. A landing's and a transition's attributes are `reef.lifecycle` (a lifecycle record as compact JSON) and `reef.landing` (the landing's id), the constants a daemon already writes (`crates/reef-lib/src/jj/oplog.rs:300,303`; [0063](0063-change-lifecycle.md) decision 3, [0064](0064-landing-service-local.md) decision 5), so a daemon reads them with the code it has. Every `ACCESS_WRITE` RPC that changes refs returns its `StoreOperation`, unset when nothing was recorded ([0029](0029-daemon-api-v1.md) decision 12). A daemon's jj operation log stays local and authoritative ([0003](0003-sqlite-for-daemon-metadata.md)): a fetch is a local operation that writes the store's bookmarks into the view's remote bookmarks for that remote (`MutableRepo::set_remote_bookmark`, `jj-lib-0.47.0/src/repo.rs:1873`) and carries the attribute `reef.store-operation` (the sequence); a push is `UpdateRefs` followed by the same local import. When the store serves `reef.api.v1.OperationService` to the hosted UI (R4.13), an `Operation` is a store operation: its id, one parent, its ref changes as effects. Lifecycle has one owner per change: once a change has a ref on a store, the store's transitions are its record and the daemon's rows mirror them; a change with no ref there stays the daemon's ([0063](0063-change-lifecycle.md)). R4.08's ephemeral mode keeps a daemon's operation entries on the store as its own data, with its own RPCs (decision 17).
11. **Evidence, provenance and certificates move as attestations: the canonical envelope, by value, with what verifies it and who witnessed it.** An `Attestation` is the envelope's canonical bytes ([0055](0055-evidence-object-format.md) decision 3), the signing key's SubjectPublicKeyInfo, and, when the key is certified, the certificate's canonical envelope and its issuer's SubjectPublicKeyInfo ([0057](0057-operator-identities-and-session-keys.md) decision 3; a sigstore key's binding statement, [0066](0066-sigstore-keyless-session-keys.md), travels in the same field), and up to 4 witnesses. Nothing is re-signed, re-encoded or summarized, so the SHA-256 id and the signature are the same on every store: that is "signatures intact". `PutAttestations` takes at most 50 ([0059](0059-executor-protocol.md) decision 4's bound) and 3 MiB of bytes fields together (`BATCH_TOO_LARGE`), all or nothing, optionally linking them to change ids ([0055](0055-evidence-object-format.md) decision 5's links). The store checks each with `reef-evidence` exactly as [0055](0055-evidence-object-format.md) decision 7 defines "valid" (envelope, key, signature, payload, then the certificate against the issuer key sent, then each witness) and decides no trust: whether it knows the issuer is R4.09's, and what policy accepts is R4.11's. It stamps `added_at`, its own receipt time, and a per-repository `sequence`; an attestation sent again with a witness the store did not hold gains it and is given a new `sequence`, so a tracking store listing `after_sequence` sees the witness. A client computes each attestation's id from its envelope and ignores `StoredAttestation.id` when they differ. `ListAttestations` filters by subject digest (`gitTree`, `reefTree`, `gitCommit`, `reefCommit`, `sha256`), predicate type, change id and `after_sequence`, in sequence order, which is how a daemon fetches others' evidence and how a tracking store replicates all of it. An attestation records no store operation ([0055](0055-evidence-object-format.md) decision 6); the subscription reports the attestation sequence instead (decision 13). Artifact bytes stay `reef.api.v1.ArtifactService`, addressed by SHA-256 ([0056](0056-evidence-artifact-store-and-retention.md)); they are not Reef objects, because evidence names them by `sha256`.

    **Witness statements carry "when a trusted clock first saw it" across machines.** A witness is a fifth predicate type in [0055](0055-evidence-object-format.md)'s format, after evidence, the two session-key types and provenance: an in-toto Statement v1 with one subject `{"name": "attestation", "digest": {"sha256": <the attestation's id>}}`, predicate type `urn:reef-vcs:witness:v1`, and predicate `{"witnessedOn": <0055 decision 2's timestamp form, YYYY-MM-DDTHH:MM:SS[.fraction]Z>, "witness": {"kind": "reef-daemon" | "reef-store", "keyId": <SHA-256 hex of the signer's SubjectPublicKeyInfo>}}`, in a DSSE envelope with one ed25519 signature under [0055](0055-evidence-object-format.md) decision 3's rules, at most 4 KiB. A `Witness` on the wire is that envelope and the signer's SubjectPublicKeyInfo. **A daemon witnesses each attestation row when the row is added**, signing with its current authority key ([0057](0057-operator-identities-and-session-keys.md) decision 2) at the row's `added_at`, and stores the witness with the row (`attestation_witnesses`, 0128 decision 12); a row added before this ticket gets one at upgrade when its `added_at` is at or after the current key's `created_at`, and none otherwise. Witnessing at add time, not at publication, is what keeps a rotation harmless: rotation, or a start that replaces a missing key file, retires a key for new signatures, but the witnesses it already made inside its life still count, and only a revocation removes them. A daemon publishing an attestation sends the witnesses it stores for it; a store forwarding one to another store (R4.12) attaches its own, signed by its key from `GetStoreInfo`, at its `added_at`. A store refuses a witness whose subject is not the attestation's id, whose signature does not verify under the key sent, whose `witness.keyId` is not the SHA-256 of the SubjectPublicKeyInfo sent, or whose envelope signature's `keyid` differs from it (`ATTESTATION_INVALID`, metadata `index`, `witness` and `why`), as the certificate path already binds a certificate's issuer `keyId` to its signer, when certifying and when checking (`crates/reef-evidence/src/session.rs:572-577`, `:856-863`). It keeps at most one witness per key id and at most 16 per attestation (a 17th key is `ATTESTATION_INVALID`, `why` `witnesses`), and a response carries at most 4: those whose key ids the request's `witness_key_ids` names, then the earliest stored. Trust is decided on the key id the verifier computed from the key that verified the signature, never on a claimed one. **Witness time is computed when a row is judged, never frozen at import.** A daemon importing an attestation records its own receipt time as the row's `added_at` and stores every valid witness with it. Whenever it judges the row ([0057](0057-operator-identities-and-session-keys.md) decision 6, amended), it uses the row's witness time: the earlier of `added_at` and the earliest `witnessedOn` among the witnesses that count at that moment. A witness counts when its key is one the evaluator trusts for witnessing, that key has no `invalid_from` (a revoked key never counts, whatever time it claims, because a witness's time is only claimed and its holder could backdate it before the revocation), and `witnessedOn` lies inside the key's own life, at or after its `created_at` and, for a retired key, before its `retired_at` (`identity_authorities`, `crates/reef-daemon/src/db/migrations/0009_identity.sql:6-10`). In R4.01 a daemon trusts for witnessing its current authority key and its retired, unrevoked ones ([0057](0057-operator-identities-and-session-keys.md) decision 2 keeps them); R4.09 adds authorities and stores a repository pins, under the same rule. Because the rule runs at every judgement against the keys' current status, a revocation recorded later, backdated with `--since` to a compromise, removes every witness the stolen key made, and each row it witnessed falls back to its own receipt time. The witness time is never later than receipt, so no witness sets a future time, and evidence never reads valid at a time no trusted clock vouched for. 0057 decision 6 is amended only in what it judges at: "the evidence row's witness time", which is its `added_at` unless a counting witness is earlier. `reef-evidence` gains a `witness` module beside `session` that signs and checks one, purely. A store's signing key is ed25519, generated by R4.02 at first start as [0057](0057-operator-identities-and-session-keys.md) decision 2 generates a daemon's, and also signs landing receipts (decision 14).
12. **Every call is safe to repeat.** `CheckObjects`, `PutObjects` and `PutAttestations` are idempotent by content address and marked `IDEMPOTENT`, `CreateRepository` by name (decision 5); reads are `NO_SIDE_EFFECTS`. `UpdateRefs` needs no request id: a call whose every update already holds (each ref is at its new commit with the visibility the update asks for, `UNSPECIFIED` matching any) succeeds and records nothing, the rule [0063](0063-change-lifecycle.md) decision 2 uses for transitions, so a retry after a lost response succeeds, and a retry that lost to another writer reports `REF_MOVED` truthfully. `reef.api.v1.LandChange` has a request id (decision 14), because a repeat after its landing finished would land again. A client retries `UNAVAILABLE`, `DEADLINE_EXCEEDED` and `RESOURCE_EXHAUSTED` from 100 ms, doubling with full jitter to 30 s, honouring `retry_after_ms` in the error's metadata, and nothing else. An interrupted upload resumes by `CheckObjects` and, for a large object, by a probe part; an interrupted download by its `resume_token`.
13. **One subscription per repository, positions are sequences, [0036](0036-operation-log-subscriptions.md)'s frame rules, and an epoch that rollback cannot hide.** `SubscribeStoreOperations { repository, after_sequence, epoch, change_ids, bookmarks }` replays what follows `after_sequence` (unset: starts at the head) and then stays live. A frame has at most 1,000 operations and 1 MiB, `head_sequence` (everything up to it was sent or filtered out, which is the cursor), `attestation_sequence` (the newest attestation's), `epoch`, and `live`; an empty frame is a keepalive every 15 s; backpressure is pull; more than 10,000 behind is `TOO_FAR_BEHIND`, and the reader then calls `ListRefs`. Filters apply on the server. A reader may see gaps in `sequence` where an operation touched only refs it cannot see. The position is a number because the store's log is linear, where [0036](0036-operation-log-subscriptions.md) decision 3 needed a frontier for jj's concurrent heads; `reef-broker` is generic over the position ([0038](0038-subscription-broker.md) decision 6), so the store's producer uses it unchanged. **The store's `epoch`** starts at 1 and increases by one whenever the store is restored from a backup (R4.18); `GetStoreInfo`, `Repository`, `ListRefsResponse`, `UpdateRefsResponse` and every subscription frame carry it. A subscription whose `epoch` is set and differs from the store's is `STORE_RESTORED`. A daemon remembers, per store repository, the epoch and the highest `head_sequence` it has accepted (`store_remotes`, 0128 decision 12), and checks every response that carries them before it imports anything: a lower epoch, or the same epoch with a lower `head_sequence`, is refused client-side as `STORE_ROLLED_BACK`, so a store cannot silently serve older refs to a daemon that has seen newer ones. A higher epoch claims a restore, which a hostile store could also claim to roll a daemon back, and an honest restore is rare: the daemon logs it at `warn`, imports nothing, and reports `STORE_RESTORED`. On detecting either, the daemon at once sets `on_store` to 0 on every row of that repository's cache, because objects written after the store's backup may be gone and 0 is always the safe value (a later push or `CheckObjects` marks them again), so no GC and no eviction removes a row whose only copy may now be local. The follower for that remote then stops until an operator runs `reef repo store-reset <repo>` (`reef.api.v1.RepositoryService.ResetStorePosition`, ADMIN). The reset calls `ListRefs`, accepts its epoch and `head_sequence` as the new baseline, sets `applied_sequence` to that `head_sequence` (the refs give the current state, so the log is not replayed) and `attestation_sequence` to 0 (attestations are listed again from the start, and imports are idempotent by id), and pushes again every local bookmark or change ref whose remote-tracking target the store no longer has. Presence does not become a broker topic and has no RPC here: the store serves `reef.api.v1.PresenceService` from a hub with [0037](0037-presence-channel.md)'s contract, for [0038](0038-subscription-broker.md) decision 9's reason (a set with no positions). That answers R2.22's open question 6.
14. **Landing on a store is `reef.api.v1`, with two additive fields.** R4.11 needs, in order: `PutObjects` and `UpdateRefs` (the change's ref, `SHARED`); `PutAttestations` (its evidence, sign-offs and provenance, with witnesses); `ChangeService.TransitionChange` to `PROPOSED`; `LandingService.LandChange`, `GetLanding`, `ListLandings`, `GetBatch` and `ListBatches`; and, for executors, `ExecutorService`'s seven RPCs and `ArtifactService`, which already pull over the network ([0059](0059-executor-protocol.md) decision 1). On a store, `repo` is decision 5's reference, `workspace` must be empty, and `revision` is a change id, a commit id or a bookmark name. The landing itself is one store operation of kind `LAND` whose ref changes move the destination bookmark and the change's ref to the landed commit; the store wrote that commit, so the daemon fetches it with `FetchCommits`. At the next API revision, `reef.api.v1` gains, amending [0064](0064-landing-service-local.md) and [0029](0029-daemon-api-v1.md):
    - `LandChangeRequest.request_id = 8`: empty, or 16 to 64 characters of `[A-Za-z0-9_-]` the client chooses once per landing it means. A server keeps, for each (caller, `request_id`), the request's repository, its `workspace` and `revision` as given, the commit `revision` resolved to, and the landing the call returned, for 24 hours. A later call with the same caller and id whose repository, `workspace` and `revision` are the same, and whose `expected_commit_id` is empty or that commit, returns that landing (with its stack) in its current state and does nothing else; any other reuse is `INVALID_ARGUMENT`, reason `REQUEST_ID_REUSED`. The retry's `revision` is compared as given and never resolved again, because `@` names a new working-copy commit once its change lands. The caller is the token id on a store and through a daemon's remote listener, `web:<session id>` through the web listener, and empty on a daemon's socket. The daemon honours the field in its landing service, before it judges or queues anything, holding a lock on the (caller, `request_id`) pair for the whole call so two concurrent calls with one id run one after the other; the rows are `landing_requests` (0128 decision 12's migration `0056`). (Clarified while writing the R4.01 brief: the first draft compared only `revision` and `expected_commit_id`, stored neither, and ignored `workspace`, so `@` from another workspace would have returned the first one's landing.) `LandChange` gains no `idempotency_level`: `buf breaking`'s `FILE` category includes `RPC_SAME_IDEMPOTENCY_LEVEL`, so setting one is a breaking change; the field's comment carries the rule, and a client retries `LandChange` only with a request id.
    - `Landing.receipt = 29`: a DSSE envelope over the landing, signed by the store's key (decision 11), empty for a landing a daemon ran. Its predicate is R4.11's.

    If R4.11 finds another call missing, it adds it to `reef.api.v1` at the next revision.
15. **Errors are [0029](0029-daemon-api-v1.md) decision 14's.** `google.rpc.Status` with one `reef.api.v1.ErrorDetail`, the nine kinds, and UPPER_SNAKE reasons documented on each RPC. New reasons: `REPOSITORY_EXISTS` (already exists), `FORMAT_UNSUPPORTED` (unsupported), `OBJECT_INVALID`, `OBJECT_TOO_LARGE`, `BATCH_TOO_LARGE`, `ATTESTATION_INVALID`, `INVALID_RESUME_TOKEN`, `REQUEST_ID_REUSED` (invalid argument), `OBJECTS_MISSING`, `REF_MOVED`, `CHANGE_ID_MISMATCH`, `STORE_RESTORED`, `STORE_ROLLED_BACK`, `STORE_INCOMPLETE` (conflict; the last two raised by the client), `BOOKMARK_PROTECTED`, `STORE_TOKEN_INVALID` (permission denied, with `state` as `REMOTE_TOKEN_INVALID` has), and the existing `REPOSITORY_NOT_FOUND`, `INVALID_PAGE_TOKEN`, `TOO_FAR_BEHIND` and `TOO_MANY_SUBSCRIPTIONS`. An object the store lacks is not an error: it is listed in `missing_ids` or answered `MISSING`, so one absent object does not fail a batch.
16. **Documented in `docs/store-protocol.md`, with a reference server in a test-only crate.** The document restates the messages and rules apart from gRPC, as [0059](0059-executor-protocol.md) decision 1 did for executors, for R6.02's store protocol specification. An in-memory server implementing every `reef.store.v1` RPC, and a conformance suite that runs against any endpoint (R6.04 grows it), land with the schema, so R4.03's client and R4.02's server are tested against the same thing. They are a new crate, `reef-store-testing` (`publish = false`), depending on `reef-api`, `reef-objects` and `reef-evidence`, not a module of `reef-testing`, which depends on no Reef crate ([0007](0007-crate-layout.md); `crates/reef-testing/tests/crate_graph.rs`, `reef_testing_has_no_non_dev_reef_dependency`).
17. **What this leaves to later tickets.** R4.02: the server, its Postgres schema, object layout, how `COMPLETE` is computed, quotas, cross-repository deduplication, the signing key's storage. R4.04: batching misses, read-ahead, eviction and offline behaviour behind 0128's `ObjectSource`. R4.05: profiles over `path_prefixes`. R4.07: when a daemon pushes and fetches, and mirroring store transitions into its lifecycle rows. R4.08: who reads a `PRIVATE` ref and its objects, and the ephemeral journal. Its expected starting shape is opaque per-daemon operation blobs: the bytes jj's `SimpleOpStore` wrote for each operation and view, stored under that daemon's own key on the store, never merged into shared op heads, with the restoring client verifying every operation id itself by writing the bytes into a scratch `SimpleOpStore` and comparing the id it returns (a store cannot, since the ids are BLAKE2b over jj's `ContentHash`, `simple_op_store.rs:154-161`). R4.08 designs it. R4.09: tokens bound to identities, roles, pinned authorities and stores for witness trust. R4.10: store-issued keys. R4.11: which bookmarks are protected, the receipt's predicate, the landing service on the store. Two of its seams are fixed here: the store's gate counts a daemon's witness only for authorities the repository pins (R4.09), so until then evidence must reach the store within its session key's life or be produced on the store; and the store writes the landed commit by rebasing with jj-lib over `ReefBackend`, with an `ObjectSource` that reads its own object storage, since `reef-objects` alone has no merge. R4.12: a store tracking another, as a client of these RPCs. R4.13: which `reef.api.v1` services the store serves. R4.18: backup, restore and the epoch's increment. R4.19: measuring all of it.

### Schema sketch

Leading comments, required by the `COMMENTS` lint, are abbreviated; `docs/store-protocol.md` is written with the protos.

```proto
syntax = "proto3";
package reef.store.v1;

import "google/protobuf/timestamp.proto";
import "reef/api/v1/options.proto"; // (reef.api.v1.access)

// repository.proto
service RepositoryService {
  rpc GetStoreInfo(GetStoreInfoRequest) returns (GetStoreInfoResponse) {
    option (reef.api.v1.access) = ACCESS_READ; option idempotency_level = NO_SIDE_EFFECTS; }
  rpc CreateRepository(CreateRepositoryRequest) returns (CreateRepositoryResponse) {
    option (reef.api.v1.access) = ACCESS_ADMIN; option idempotency_level = IDEMPOTENT; }
  rpc GetRepository(GetRepositoryRequest) returns (GetRepositoryResponse) {
    option (reef.api.v1.access) = ACCESS_READ; option idempotency_level = NO_SIDE_EFFECTS; }
}
message GetStoreInfoRequest {}
message GetStoreInfoResponse {
  uint32 store_revision = 1;
  uint32 api_revision = 2;
  repeated uint32 object_formats = 3;   // [1]
  uint32 max_object_bytes = 4;          // 16777216
  uint32 max_batch_bytes = 5;           // 3145728: object or attestation bytes per request or frame
  uint32 max_check_ids = 6;             // 10000
  string version = 7;                   // the server's release
  uint32 max_part_bytes = 8;            // 1048576; also the largest object sent whole
  uint32 max_batch_entries = 9;         // 4096
  uint64 epoch = 10;                    // decision 13
  bytes signing_public_key = 11;        // DER SubjectPublicKeyInfo, ed25519 (decision 11)
  string signing_key_id = 12;           // SHA-256 hex of signing_public_key
}
message Repository {
  string id = 1;                        // 16 hex
  string name = 2;
  uint32 object_format = 3;
  google.protobuf.Timestamp created_at = 4;
  uint64 head_sequence = 5;
  uint64 attestation_sequence = 6;
  uint64 epoch = 7;
  string default_bookmark = 8;          // a clone checks it out; a landing with no destination moves it; empty: none
}
message CreateRepositoryRequest { string name = 1; uint32 object_format = 2; string default_bookmark = 3; }
message CreateRepositoryResponse {
  Repository repository = 1;
  StoreOperation operation = 2;         // unset when already_existed
  bool already_existed = 3;
}
message GetRepositoryRequest { string repository = 1; }
message GetRepositoryResponse { Repository repository = 1; }

// objects.proto
service ObjectService {
  rpc CheckObjects(CheckObjectsRequest) returns (CheckObjectsResponse) {
    option (reef.api.v1.access) = ACCESS_WRITE; option idempotency_level = IDEMPOTENT; }
  rpc PutObjects(PutObjectsRequest) returns (PutObjectsResponse) {
    option (reef.api.v1.access) = ACCESS_WRITE; option idempotency_level = IDEMPOTENT; }
  rpc FetchObjects(FetchObjectsRequest) returns (stream FetchObjectsResponse) {
    option (reef.api.v1.access) = ACCESS_READ; option idempotency_level = NO_SIDE_EFFECTS; }
  rpc FetchCommits(FetchCommitsRequest) returns (stream FetchCommitsResponse) {
    option (reef.api.v1.access) = ACCESS_READ; option idempotency_level = NO_SIDE_EFFECTS; }
}
enum ObjectState {
  OBJECT_STATE_UNSPECIFIED = 0;         // never sent
  OBJECT_STATE_MISSING = 1;
  OBJECT_STATE_PRESENT = 2;             // stored; something it references may not be
  OBJECT_STATE_COMPLETE = 3;            // stored, with everything reachable from it
}
// Bytes [offset, offset + len(data)) of an encoding of `size` bytes, over 1 MiB,
// whose id is `id`. offset is a multiple of 1048576; data is 1048576 bytes
// except in the part that ends at `size`.
message ObjectPart {
  bytes id = 1;                         // 32 bytes
  uint64 size = 2;                      // 1048577 to 16777216
  uint64 offset = 3;
  bytes data = 4;
  bool complete = 5;                    // responses only: OBJECT_STATE_COMPLETE on the store
}
message PartResult {
  bytes id = 1;
  uint64 received = 2;                  // bytes of the object the store holds
  ObjectState state = 3;                // set once received == size
}
message CheckObjectsRequest { string repository = 1; repeated bytes ids = 2; }
message CheckObjectsResponse {
  repeated ObjectState states = 1;      // one per id, in request order
  google.protobuf.Timestamp retained_until = 2;
}
message PutObjectsRequest {
  string repository = 1;
  repeated bytes objects = 2;           // whole canonical encodings, each at most 1 MiB
  repeated ObjectPart parts = 3;        // of objects over 1 MiB, in offset order
}
message PutObjectsResponse {
  repeated bytes ids = 1;               // one per entry of `objects`, in order
  repeated ObjectState states = 2;      // one per entry of `objects`, in order
  repeated PartResult parts = 3;        // one per entry of `parts`, in order
  google.protobuf.Timestamp retained_until = 4;
}
enum Closure {
  CLOSURE_UNSPECIFIED = 0;              // exactly the ids named
  CLOSURE_TREES = 1;                    // ids are root trees; every tree under them
  CLOSURE_FILES = 2;                    // also chunk lists, blobs and symlinks
}
message FetchObjectsRequest {
  string repository = 1;
  repeated bytes ids = 2;               // at most 10,000
  Closure closure = 3;
  repeated string path_prefixes = 4;    // repository paths, '/' separated; empty: everything
  repeated bytes have_ids = 5;          // root trees held with the same closure; at most 16
  string resume_token = 6;
}
// A frame holds whole objects (with `complete`) or parts of one object, never both.
message FetchObjectsResponse {
  repeated bytes objects = 1;           // each at most 1 MiB; at most 3 MiB together
  repeated bytes missing_ids = 2;
  string resume_token = 3;
  bool done = 4;                        // true on the last frame only
  repeated bool complete = 5;           // one per entry of `objects`
  repeated ObjectPart parts = 6;
}
message FetchCommitsRequest {
  string repository = 1;
  repeated bytes want_ids = 2;          // at most 1,024
  repeated bytes have_ids = 3;          // at most 1,024
  string resume_token = 4;
}
message FetchCommitsResponse {
  repeated bytes commits = 1;           // each at most 1 MiB; at most 3 MiB together
  repeated bytes missing_ids = 2;       // wants the store lacks
  repeated bytes unknown_have_ids = 3;  // first frame only
  string resume_token = 4;
  bool done = 5;
  repeated bool complete = 6;           // one per entry of `commits`
  repeated ObjectPart parts = 7;        // a commit over 1 MiB
}

// refs.proto
service RefService {
  rpc ListRefs(ListRefsRequest) returns (ListRefsResponse) {
    option (reef.api.v1.access) = ACCESS_READ; option idempotency_level = NO_SIDE_EFFECTS; }
  rpc UpdateRefs(UpdateRefsRequest) returns (UpdateRefsResponse) {
    option (reef.api.v1.access) = ACCESS_WRITE; option idempotency_level = IDEMPOTENT; }
}
message Ref { oneof name { string bookmark = 1; string change_id = 2; } } // change_id: 32 hex
enum Visibility { VISIBILITY_UNSPECIFIED = 0; VISIBILITY_SHARED = 1; VISIBILITY_PRIVATE = 2; }
                                        // UNSPECIFIED: SHARED on create, unchanged on update; bookmarks are always SHARED
message RefState {
  Ref ref = 1;
  string commit_id = 2;                 // 64 hex
  Visibility visibility = 3;
  string owner_identity_id = 4;         // empty until R4.09 links tokens
  string owner_token_id = 5;
  uint64 updated_sequence = 6;
}
message RefUpdate {
  Ref ref = 1;
  string expected_commit_id = 2;        // empty: the ref must not exist
  string new_commit_id = 3;             // empty: delete
  Visibility visibility = 4;
}
message RefChange { Ref ref = 1; string old_commit_id = 2; string new_commit_id = 3; Visibility visibility = 4; }
message ListRefsRequest {
  string repository = 1;
  repeated string bookmarks = 2;        // ORed; with change_ids empty too: every ref
  repeated string change_ids = 3;
  int32 page_size = 4; string page_token = 5;
}
message ListRefsResponse {
  repeated RefState refs = 1;
  uint64 head_sequence = 2;
  string next_page_token = 3;
  uint64 epoch = 4;
}
message UpdateRefsRequest {
  string repository = 1;
  repeated RefUpdate updates = 2;       // 1 to 1,000, one per ref
  string description = 3;               // at most 1 KiB
  string agent = 4;                     // the reef-agent value, declared
}
message UpdateRefsResponse {
  StoreOperation operation = 1;         // unset: nothing changed
  uint64 head_sequence = 2;
  uint64 epoch = 3;
}

// log.proto
service LogService {
  rpc ListStoreOperations(ListStoreOperationsRequest) returns (ListStoreOperationsResponse) {
    option (reef.api.v1.access) = ACCESS_READ; option idempotency_level = NO_SIDE_EFFECTS; }
  rpc SubscribeStoreOperations(SubscribeStoreOperationsRequest) returns (stream SubscribeStoreOperationsResponse) {
    option (reef.api.v1.access) = ACCESS_READ; option idempotency_level = NO_SIDE_EFFECTS; }
}
enum StoreOperationKind {
  STORE_OPERATION_KIND_UNSPECIFIED = 0; // a kind this reader does not know
  STORE_OPERATION_KIND_REPOSITORY = 1;  // created
  STORE_OPERATION_KIND_REFS = 2;        // UpdateRefs
  STORE_OPERATION_KIND_TRANSITION = 3;  // reef.lifecycle, no ref change
  STORE_OPERATION_KIND_LAND = 4;        // reef.lifecycle and reef.landing, with ref changes
}
message StoreOperation {
  string id = 1;                        // 64 hex, opaque, assigned by the store
  string repository_id = 2;
  uint64 sequence = 3;
  StoreOperationKind kind = 4;
  google.protobuf.Timestamp recorded_at = 5;
  string description = 6;
  string identity_id = 7; string token_id = 8; string agent = 9;
  repeated RefChange ref_changes = 10;
  map<string, string> attributes = 11;
}
message ListStoreOperationsRequest {
  string repository = 1;
  uint64 after_sequence = 2;            // 0: from the first
  int32 page_size = 3; string page_token = 4;
}
message ListStoreOperationsResponse { repeated StoreOperation operations = 1; string next_page_token = 2; }
message SubscribeStoreOperationsRequest {
  string repository = 1;
  optional uint64 after_sequence = 2;   // unset: start at the head
  repeated string change_ids = 3;       // ORed with bookmarks; both empty: everything
  repeated string bookmarks = 4;
  optional uint64 epoch = 5;            // set with after_sequence; another epoch is STORE_RESTORED
}
message SubscribeStoreOperationsResponse {
  repeated StoreOperation operations = 1;
  uint64 head_sequence = 2;
  uint64 attestation_sequence = 3;
  bool live = 4;
  uint64 epoch = 5;
}

// attestations.proto
service AttestationService {
  rpc PutAttestations(PutAttestationsRequest) returns (PutAttestationsResponse) {
    option (reef.api.v1.access) = ACCESS_WRITE; option idempotency_level = IDEMPOTENT; }
  rpc ListAttestations(ListAttestationsRequest) returns (ListAttestationsResponse) {
    option (reef.api.v1.access) = ACCESS_READ; option idempotency_level = NO_SIDE_EFFECTS; }
}
message Witness {
  bytes envelope = 1;                   // urn:reef-vcs:witness:v1, canonical DSSE, at most 4 KiB
  bytes public_key = 2;                 // DER SubjectPublicKeyInfo of its signer
}
message Attestation {
  bytes envelope = 1;                   // ADR 0055's canonical DSSE envelope, at most 64 KiB
  bytes public_key = 2;                 // DER SubjectPublicKeyInfo of the signer
  bytes certificate = 3;                // canonical envelope binding the key; empty: uncertified
  bytes issuer_public_key = 4;          // DER SubjectPublicKeyInfo of the certificate's signer
  repeated Witness witnesses = 5;       // at most 4; a response: witness_key_ids' first, then the earliest stored
}
message StoredAttestation {
  Attestation attestation = 1;
  string id = 2;                        // SHA-256 of the envelope, hex; a client recomputes it
  uint64 sequence = 3;                  // new when the attestation gains a witness
  google.protobuf.Timestamp added_at = 4; // this store's receipt
  repeated string change_ids = 5;
}
message SubjectDigest { string key = 1; string hex = 2; } // key: gitTree, reefTree, gitCommit, reefCommit, sha256
message PutAttestationsRequest {
  string repository = 1;
  repeated Attestation attestations = 2; // 1 to 50, at most 3 MiB of bytes fields together
  repeated string change_ids = 3;        // links for every attestation in the call
}
message PutAttestationsResponse { repeated StoredAttestation stored = 1; } // in order; an existing one keeps its sequence unless it gains a witness
message ListAttestationsRequest {
  string repository = 1;
  repeated SubjectDigest subjects = 2;
  repeated string predicate_types = 3;
  repeated string change_ids = 4;
  repeated string ids = 5;
  uint64 after_sequence = 6;
  int32 page_size = 7; string page_token = 8;  // a page is also cut at 3 MiB
  repeated string witness_key_ids = 9;  // witnesses under these key ids are returned first
}
message ListAttestationsResponse { repeated StoredAttestation attestations = 1; string next_page_token = 2; }
```

`reef.api.v1` additions, all at API revision 79: `LandChangeRequest.request_id = 8`, `Landing.receipt = 29` (decision 14), and `RepositoryService.ResetStorePosition` (ADMIN; decision 13):

```proto
// repositories.proto (reef.api.v1)
rpc ResetStorePosition(ResetStorePositionRequest) returns (ResetStorePositionResponse) {
  option (reef.api.v1.access) = ACCESS_ADMIN; }
message ResetStorePositionRequest {
  string repo = 1;                      // by id or path, as every reef.api.v1 request
  string remote = 2;                    // the store_remotes name; empty: "origin"
}
message ResetStorePositionResponse {
  uint64 epoch = 1;                     // the store's epoch, accepted as the new baseline
  uint64 head_sequence = 2;             // applied_sequence is set to it
  repeated string repushed_refs = 3;    // bookmarks and change ids pushed again, as given to UpdateRefs
}
```

It fails with `REPOSITORY_NOT_FOUND`, and with `FAILED_PRECONDITION`, reason `NOT_FOLLOWING_A_STORE`, when the repository has no `store_remotes` row of that name.

## Consequences

- R4.02 implements five services and chooses nothing about the wire. Its obligations are stated as contracts: verify and decode before storing, the three object states, `retained_until`, the `COMPLETE` check in `UpdateRefs`, one linear log per repository, sequences for attestations, an epoch that rises on restore, and a signing key.
- A fresh machine needs `GetRepository`, `ListRefs`, `FetchCommits` and then `FetchObjects` as files are read: the first exit criterion with four calls. R4.05's prefetch is `CLOSURE_FILES` with `path_prefixes`.
- Federation (R4.12) is a store acting as a client of another: `SubscribeStoreOperations`, `FetchCommits`, `FetchObjects` with `CLOSURE_FILES`, `ListAttestations(after_sequence)`, and the same writes upstream, each attestation gaining the forwarding store's witness. It adds configuration, not RPCs.
- A daemon keeps two logs in view: its jj log and the store's sequence it has applied. Undo stays local; nothing a daemon undoes moves a store ref except through `UpdateRefs`.
- An object id is a capability inside a repository: a caller with READ who knows a private draft's object id can fetch it. Ids are 256-bit and never listed to callers who cannot see the ref; R4.08 may add a reachability check.
- Until R4.09 lets a repository pin other authorities, a daemon counts only its own unrevoked witnesses, so evidence signed with a one-hour session key on another machine and fetched more than an hour later reads `EXPIRED` here. Evidence a daemon added itself is witnessed by itself and keeps its time, across rotations. A row added before this ticket and before the daemon's current authority key has no witness, and reads at its receipt time on any other machine.
- Every message stays under tonic's default limit, so the store's listener can serve `reef.store.v1` and `reef.api.v1` with one limit. A tree or commit over 1 MiB costs a few calls more than a small one.
- We maintain a second revision number and digest list, a protocol document and a reference server.
- The threat model gains S-432 (a store serves corrupt or substituted objects: fixed, every object is hashed and decoded on receipt and a part's assembled bytes must hash to its id), S-433 (a client uploads corrupt objects or forged parts: fixed, the store verifies before storing and keeps no unverified object), S-434 (a store rolls refs back: fixed, within an epoch by the client's check, and across epochs because a higher epoch stops the follower until an operator confirms it with `reef repo store-reset`), S-435 (object ids as capabilities within a repository: accepted until R4.08), S-436 (a client fills a store with unreferenced objects: follow-up, R4.02's quotas and R4.09's roles), S-437 (a forged witness time: fixed, a witness counts only when the verifier computed its key id from the verifying key, trusts that key, holds no revocation for it at the moment of judgement, and finds the time inside the key's life; the time is computed at each judgement, so a later backdated revocation removes a stolen key's witnesses, and it is never later than receipt), S-438 (a replayed or retried `LandChange` lands twice: fixed by `request_id`), S-445 (a store reports `COMPLETE` or `complete` for what it does not keep: accepted, a lazy client trusts its store's durability for `on_store` rows, `reef fsck --store` compares, and `reef repo store-reset` covers a restore).
- We would revisit decision 8's single round if clients often lose their record of what a store gave them, and decision 10 if a store must show daemons' own operations (R4.08's ephemeral mode is the first case, and it keeps them as opaque data).

## Alternatives considered

- **Put the synchronization RPCs in `reef.api.v1`.** One package and one revision. Rejected: the web UI's and SDKs' surface would gain object transfer nobody but a daemon calls and `bytes` ids beside hex ones in one package, and the R2.01 brief already promised a package.
- **Restate landing, evidence and jobs in `reef.store.v1`.** A self-contained store API. Rejected: two schemas for one call, against [0029](0029-daemon-api-v1.md) decision 1, and the CLI and web UI would need to know which they talk to. The two things a network landing needs that the local one lacked, a request id and a receipt, are fields.
- **Replicate jj's operation log to the store.** The store would know "every daemon's state through the operation log" literally. Rejected: views hold one machine's working copies and remote views, `SimpleOpStore` ids are Blake2b over jj's `ContentHash` and not over bytes a store can verify without jj-lib, concurrent heads from a thousand agents would need merging on the store, and [0003](0003-sqlite-for-daemon-metadata.md) keeps the log authoritative in the repository. Refs with a linear log give landing, subscriptions and federation what they need.
- **Speak git's wire protocol with Reef objects.** Rejected by [0011](0011-hash-and-object-backend-by-phase.md) already ("the store protocol would have to speak git objects"); packfile negotiation also assumes whole-history clients.
- **Client-streaming uploads.** One call per push. Rejected: a retry restarts the stream, load balancers and per-call deadlines handle unary calls better, and [0056](0056-evidence-artifact-store-and-retention.md)'s unary upload already works this way.
- **A 20 MiB message limit so a 16 MiB object travels whole.** Rejected: it would be the one limit on the listener that differs, and with chunks of at most 256 KiB (0128 decision 3) only a huge tree or commit exceeds 1 MiB, which parts carry.
- **Multi-round have/want negotiation.** Needed when a client does not know what the server has. Here it records it, `CheckObjects`' `COMPLETE` stops a descent, and `unknown_have_ids` covers the rest.
- **Frontier positions on the store.** Uniform with [0036](0036-operation-log-subscriptions.md). Rejected: the store's log has one head by construction, and a number is what Postgres orders and what R4.19 will measure.
- **Carry an id with each object for cheaper routing.** Rejected: a receiver would be tempted to trust it, and BLAKE3 over 3 MiB costs about a millisecond. Parts carry one only because a part cannot be hashed alone.
- **Request ids on `UpdateRefs`.** Exactly-once without reading the state. Rejected: the store would keep a table of them, and the already-applied rule gives the same result for a retry. `LandChange` has no such rule, since a finished landing is not "already applied" to a new request.
- **Witness time from the receiving store only.** Rejected: one-hour session keys make every attestation published more than an hour after it was signed read `EXPIRED`.
- **Re-signing attestations at the store, or wrapping them in a store envelope.** Rejected: their ids would change across stores and the original signer would no longer be what policy reads; witnesses add time without touching the signed bytes.

## Open questions

- **Who may add a witness to an attestation that already exists (R4.09, R4.12).** Decision 11 keeps one witness per key id, at most 16, and gives the attestation a new `sequence` for each. Any writer can therefore fill the slots with witnesses under throwaway keys, ahead of a forwarding store's or a pinned authority's, and make every tracker re-list the attestation. Binding a later witness to a caller whose token is linked to the witness key's identity needs R4.09's identities, and R4.12 decides which stores add witnesses when forwarding.
- **How a store's gate learns a daemon authority's revocation (R4.09, R4.11).** The witness rule is evaluated against current key status, which a daemon holds for its own keys only. A store that counts a pinned daemon's witnesses needs that daemon's revocations, with their backdated `invalid_from`, and no RPC carries them yet. The same holds for a revoked session key, session or identity: a daemon's push sends what such a key signed, with its certificate and witnesses, and nothing it sends says the key is revoked (R4.03 PR 10c-2).

## Amendment, 2026-12-29 (R4.03 PR 10a): a lost `UpdateRefs` answer, and answers out of order

**Decision 12, a lost `UpdateRefs` answer.** A call whose every update already holds still succeeds and records nothing. That does not make sending it again safe: if the store applied the call and another writer then put a ref back where it was, the same call applies a second time and undoes that writer's work. So a client does not send an `UpdateRefs` again on the answer alone. Before the first request it keeps the repository's `epoch` and `head_sequence`. After a request with no usable answer it asks `GetRepository`, where a changed epoch or a lower `head_sequence` stops the call with that error, and then pages `ListStoreOperations` after the kept `head_sequence`.

**The listing says how far it reaches.** `ListStoreOperationsResponse` gains `head_sequence = 3` and `epoch = 4`, read with each page and meaning what they mean in a subscription frame (`STORE_REVISION` 2). The log is complete when its last page's `head_sequence` is at least the one `GetRepository` answered; asking `GetRepository` first means that everything recorded before that answer must be in the log. An incomplete log is read again within the retry budget, and if it never gets there the outcome is unknown. A store without the field answers 0, which is never complete. An operation that applied the call counts in any log. Only a complete log may say anything else, that another operation moved one of the call's refs or that none named them, since the call's own operation may be in the part not read.

**What the log says.** An operation of kind `REFS` applied the call when everything it changed is one of the call's updates and every update that changes something is among its changes. An update changes something when its expected and new commit differ, or when it names a visibility for a change ref, which a store records even when the ref already has it; any other update need not be recorded. Such an operation is the answer, even if a later one moved a ref again, and another writer's identical update counts as this one. If a complete log shows other operations naming one of the call's refs, the answer is `REF_MOVED` and nothing is sent again. Only when it names none of them is the call sent again, within the retry budget, against the same starting `head_sequence`. A resend answered with no operation is looked up in the log once more, since the first request may have arrived in between. The log rather than each ref's `updated_sequence` decides, because a push's last call moves one ref and deletes others in one operation, a deleted ref has no `updated_sequence` at all, and one rule over the whole call is easier to prove than one per ref.

**What the caller is told.** Once a request has gone out and the store has not refused it, the call ends in success, `REF_MOVED`, a restored or rolled-back store, or an unknown outcome, never in an error that reads as "not applied": a spent budget, a later refusal, an answer that fails its checks and a position that cannot be saved all leave the outcome unknown, except that when the store's answer already shows the update applied, the failure to save says so.

**Which failures are retried.** A failure of the connection itself counts as `UNAVAILABLE`, whatever code a gRPC library gives it. A certificate refused when reconnecting is final, as on the first connection.

**Known limit.** A first request still on its way when the log is read is not in it. If that read finds nothing, the call is sent again and applies, and the delayed first request then arrives after another writer has put a ref back to the commit it expects, it applies too. This holds for creates and deletes as for moves. Closing it needs a request id in `UpdateRefs`, which this amendment does not add.

**Decision 13, answers out of order.** A client with several requests in flight can receive an answer the store gave before one already received. A response is compared with the position saved when its request was sent, not with the newest saved one: lower than that is a rollback, and lower than the newest only is an older answer. The saved position only moves forward. A listing page of the log is a replay, as a subscription's replayed frame is: its epoch is compared with the saved one, and its `head_sequence` must not fall behind the listing's `after_sequence` or an earlier page's. It is not compared with the saved `head_sequence`: `GetRepository` answers the newest head the store has recorded, and a page of the log may lag that head, though not the cursor it was asked from. The completeness rule above catches a page that lags.

**Decision 10, the size of a log page.** A `ListStoreOperations` page is cut at 3,145,728 bytes of its operations' encodings, as well as by `page_size`, and holds at least one while any remain. One update of 1,000 long bookmark names records an operation of over 300 KiB, so a page cut by count alone can pass the 4 MiB message limit with writes that were all accepted, and no reader can then get past it.

**Decision 11, change ids.** `PutAttestations` with a change id that is not 32 lowercase hex digits is `INVALID_ARGUMENT` with an empty reason, and nothing is stored. A stored link appears in every listing of its attestation, and a client refuses a listing that holds a change id it cannot read, so one bad call would otherwise fail those listings for good.

**Decision 11, a put is acknowledged.** `PutAttestationsResponse.stored` keeps `id`, `sequence`, `added_at` and `change_ids`, in request order, and leaves `attestation` unset. A store keeps the certificate of the first put, which a later put need not send, so an answer that carried attestations was not bounded by the request: 50 of them, each certified by an earlier call, passed 7 MB. Each `id` is the SHA-256 of the envelope's canonical form, whatever form was sent, so a client sends the canonical form and compares each `id` with the SHA-256 of what it sent. A caller that wants the stored form lists by `ids`.

**Decision 11, what an attestation holds.** At most 64 change ids, counted after a put's ids are merged with the stored ones, duplicates once; a put that would pass it is `ATTESTATION_INVALID`, `why` `change_ids`. An `issuer_public_key` with no certificate is `why` `certificate`, since nothing checks it. An envelope over 65,536 bytes as sent, or in canonical form, which is the form stored and listed, is `why` `size`. A `ListAttestations` page is cut at 3,145,728 bytes of its encoded attestations, change ids and witnesses included, and holds at least one while any remain.

## Amendment, 2026-12-29 (#747): what a later put of an attestation adds

**Decision 11, a new `sequence` for every addition.** A stored attestation gains a witness under a key id it does not hold, a certificate when it holds none, and change ids it is not linked to. Any of these gives it a new `sequence`: one per attestation per call, whatever the call adds and however many of its entries name the attestation. A call that adds nothing leaves the `sequence` and the attestation chain as they were. Before this, a later certificate was dropped under a successful answer, and new change ids kept the old `sequence`, so a reader listing `after_sequence` never learned of them.

**Decision 11, one certificate.** Another certificate, or another issuer key, for an attestation that holds one is `ATTESTATION_INVALID`, `why` `certificate_held`, and the call stores nothing, also when two of its entries disagree. The same certificate again and an entry with none are accepted. "The same" is equal bytes of the canonical envelope and the issuer key for a daemon's certificate, which is now stored in that form, and equal JSON for a Sigstore bundle, stored as first sent. A bundle with a key repeated in one object, at any depth, is refused before it is compared or stored: two parsers can keep different copies, so two bundles that name different identities could be equal JSON. A client that is refused sends the attestation again without its certificate, and checks whether it trusts the one held; one from an issuer it does not trust counts as none.

Keeping the first silently would let any writer keep out the signer's own certificate: the store decides no trust, so a certificate from an issuer key the writer made up is valid to it. Refusing says so to the client that lost. It does not stop the writer who got there first (S-457); R4.09, which pins authorities, decides who may set or replace a certificate. Holding one certificate per issuer up to a bound was rejected for now: issuer keys cost nothing, so a writer fills any bound.

**The one exception: a second witness statement under a held key.** A put never succeeds while dropping what it carried, except here. A witness under a key id the attestation already has one under is skipped without an error, also when it states something else, and the first is kept (0129 decision 7). Refusing it, as for a certificate, was rejected: a refusal would stop every push of a daemon that was restored from a backup and witnessed again. The price: only the holder of the key can make a second statement, but any writer who holds a later one can put it first. The key's own daemon then gets a success and its earlier statement is dropped, silently (S-457), which can cost a verdict, since evidence is judged at its earliest trusted witness. R4.09 decides whether an earlier statement of the same key may replace a later one.

**What the attestation chain covers** (0129 decision 8). A `sequence` now stands for a certificate and links as much as for witnesses, and G1 of that decision, that no `(epoch, sequence)` is shown with two histories, needs the chain to tell them apart. Over the id and the witness key ids alone, a restored store that gave one sequence to other change ids, or to another certificate, would reproduce the chain the ledger holds. The chain at a row's `sequence` is over the previous chain, the id, each witness's key id and envelope in stored order, the certificate, the issuer key, and the change ids in byte order. It covers neither `added_at` nor the order the change ids are stored and listed in: two histories that differ only there have one chain. A key can state two times for one attestation, so its id alone would not tell those two histories apart.

## Amendment, 2026-12-30 (R4.04 PR 1): `ConfirmObjects`, and a have skips files

`STORE_REVISION` is 3.

**Decision 7 gains a second question.** A daemon that removes a copy to free disk space must know that the store will still have the object later, and `CheckObjects` cannot say so. Its `COMPLETE` means held today, whether or not a ref reaches the object. It takes WRITE access, so a reader could never free anything. It extends the retention of every id asked about, which is a write per object. And it carries no epoch, so a restore between the answer and the removal would go unseen.

`ConfirmObjects { repository, ids }` takes at most 10,000 ids, READ access and has no side effects. It answers one `ObjectHold` per id, in request order, with the repository's `epoch` and `head_sequence`, which a client checks as it checks `ListRefs`' (decision 13). `NONE`: the store does not hold the object. `TEMPORARY`: it does, and promises nothing beyond the retention time it last answered. `ANCHORED`: the store keeps the object fetchable until the later of one retention window after this answer and one retention window after the last ref stops reaching it. The promise is about what the store keeps, not how: a store may answer `ANCHORED` for an object no ref reaches any more if it is certain to keep it that long. Only a replica that may speak for the store answers ([0129](0129-store-server.md) decision 8). `UNIMPLEMENTED` means that the store cannot say, and a client then removes nothing. Existence stays per repository. A reader learns from this call what they learn from `FetchObjects`, and also whether a ref reaches the object.

`MemoryStore` had let a collection take an object the moment its last ref moved away. It now keeps what a ref stops naming for one window, its window being the 24 hours of decision 7.

**Decision 8: a have skips files.** `FetchObjects` skips a file or symlink, as it does a subtree, whose id equals the have's at the same path. That is safe only for a client that still holds the have's whole closure, as `closure` says, under the `path_prefixes` it asks for. It sends no other root as a have, since it would not be told about the files it lacks.

## Amendment, 2027-01-01 (R4.02 PR 3b): a store's limits on a commit

A store takes a commit of at most 1,024 parents and 2,047 trees. A `PutObjects` that carries one over either is refused whole, sent whole or as the last part of a large object: `INVALID_ARGUMENT` with an empty reason and metadata `limit` (`commit_parents` or `commit_trees`), `count` and `id`. A client does not send it again, and says which commit it is.

It is a limit of the store, not of the object format (ADR 0128): a repository with such a commit works locally, and only a push of that history to a store is refused. A merge has far fewer parents than this. The format allows about 524,000, and planning a fetch of a history looks each parent up, so commits of that size let one stored object make every caller of a replica wait. `predecessors` are bounded by the object's size alone, since a store neither walks nor joins them.

`MemoryStore` refuses the same commits, and the conformance case `commits_over_the_limits_are_refused` holds a later store to it.

## Amendment, 2027-01-01 (R4.03 PR 10c-2): change ids for each attestation

Decision 11 gave a `PutAttestations` call one list of change ids, which every attestation of the call got. A daemon's push sends evidence and provenance that each belong to their own change, so with one list it has to make one call for each change: 1,000 calls for a first push of 1,000 commits that each have some. Nothing records a reason for the single list, and no store serves the call yet.

`PutAttestationsRequest` gains `attestation_change_ids = 4`, a list of `ChangeIdList`, one for each attestation in the order of `attestations` (`STORE_REVISION` 4). A call gives its links as one list for all, in `change_ids`, or one for each, in `attestation_change_ids`. A call that sets both is refused: no caller needs the union, a client that fills both by mistake would link every attestation to every id, and no call removes a link. Allowing both later breaks no client.

The new field is empty or as long as `attestations`; another length is `INVALID_ARGUMENT` with an empty reason, as is a change id in either field that is not 32 lowercase hex digits, and nothing is stored. The refusal of an id in `attestation_change_ids` carries the metadata `index`, the attestation's position in `attestations`. The limit of 64 change ids an attestation holds is unchanged. `change_ids` keeps its meaning. R4.02's PR 5 serves both fields.

A store before revision 4 ignores `attestation_change_ids`, stores the attestations without those links and answers success. A client therefore checks that each entry of the answer holds, in `change_ids`, the ids it sent for that attestation, and reports a store that left them out as too old. What such a store stored stays; sending the same attestations again to a store at revision 4 adds the links.

## Amendment, 2027-01-01 (R4.03 PR 10c-2): what a daemon's push sends

Decision 11 says a daemon publishing an attestation sends the witnesses it stores for it. It sends at most 16, the store's limit: its own first, its current authority's before the others, then the earliest. A store that holds others refuses the row at the first witness it has no place for (`why` `witnesses`, metadata `witness`), and the daemon sends it again without that one and those after it, so its own go where there is room. A store with no room for a change id refuses the row (`why` `change_ids`), and the daemon sends it again with none, which still adds its certificate and witnesses. A store too old to keep change ids ends the send, and what it was sent stays owed.

**What a daemon's store was given.** The commits this daemon's pushes sent it and it acknowledged, and all they reach. The daemon remembers them as commits, not as refs: a ref forgets what an amend or a landing replaced. It takes nothing from the jj view, whose remote bookmarks name a remote and not the store behind it, and it does not ask the store. A store that was restored, rolled back or replaced was given nothing. So evidence about a branch that only another daemon on the repository pushed does not go today: it goes once this daemon pushes something above it, or with the import of that ref (PR 11).

**Evidence goes only when the store was given a commit with the evidence's tree.** A link to a given commit with another tree makes nothing due. So what a landing pinned goes if the version that was judged was pushed; if it never was, the store does not learn of it. This is intended: sending it would tell a store about work it never got.

**Change ids.** A provenance record goes with the change it names. Evidence goes only with the change ids of its own links, and a link counts only when the store was given a commit of its change with the evidence's tree (0055 decision 5: a describe or a tree-keeping rebase keeps the evidence). Those links are the ones adds named and the ones a landing writes, from each change it lands and the evidence it pins for it to the commit it landed. A person's pass goes with the change of the add that first stored it and no other (0112), and so does a pass signed by a key the daemon does not know to be another's. One exception: evidence deleted while it is owed and added again for another change goes with both changes' ids, since the daemon takes the second add for the first, and a store's change id binds nothing. Evidence with no such link goes with none: having the tree of a pushed commit links it to nothing.

**A store's change id never binds a person's pass.** What binds it is the commit and base it was given on (0112): the daemon holds them for the first add, and they are not sent. So a sign-off cannot be judged on another machine yet, and a reader or a store's gate must not take a link to a change as approval of that change's diff.
