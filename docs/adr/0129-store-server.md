# 0129. Store server

- Status: accepted
- Date: 2026-12-27
- Ticket: R4.02
- Amends:
  - [0127](0127-store-protocol.md):
    - Decision 15, with `docs/store-protocol.md:126` and `:179`. The subscription limit is per serving process, not store-wide. `TOO_MANY_SUBSCRIPTIONS`' `limit` is the number that refused, and new metadata `bound` names which bound it was: `connection`, `token` or `replica`. `UNAVAILABLE` gains metadata `cause` (`not_owner`, `repository_blocked`) where decision 8 refuses.
    - Decision 13. The epoch a response, frame or `Repository` carries is its repository's epoch, so `reef-store repo-reset` can raise one repository's epoch alone, and `GetStoreInfo` reports the store's floor. A store-wide raise happens when an operator's `restore-finish --takeover` takes over a restored database, to one above every epoch the database or the bucket's marker holds. `--same-history` keeps every epoch, when the bucket proves nothing shown was lost (decision 8).
    - Decision 10's operation id. It is the hex of the log's hash chain at that operation, opaque as before, instead of an id derived from position.
  - [0056](0056-evidence-artifact-store-and-retention.md), decision 2: "R4.02's blob storage" is the store's bucket. This record reserves its `r/<repo>/a/` prefix, and the `ArtifactBytes` implementation over it is R4.07's.
  - [0049](0049-remote-listener.md), for the store's listener only:
    - Decision 3: 256 handshakes at once, not 64.
    - Decision 5: a revoked token's streams end with the revocation's notice, or within 30 s when the notice is lost, and about 53 s in the one case of the amendment of 2026-12-30 (PR 2c-1).
    - Decision 8: the 16-stream cap per token counts fetch streams only.
    - Decision 11:
      - 4,096 connections per replica and 256 per address, counted after PROXY protocol from trusted load balancers;
      - an address that showed a live token within 10 minutes is never put in backoff.
  - [0009](0009-error-and-logging-conventions.md): the store binary installs its own subscriber over `reef_client::logging::stderr_layer`, and its field names come from `reef_store::telemetry::fields`, because the store links neither `reef-lib` nor `reef-daemon`.

The store's signing key is generated as 0127 decision 11 says, with [0057](0057-operator-identities-and-session-keys.md) decision 2's generator. 0127 decision 17 leaves "the signing key's storage" to R4.02, so its sealed custody here amends nothing.

The protocol is [0127](0127-store-protocol.md); the object bytes are [0128](0128-reef-object-backend.md)'s.

## Context

R4.02 is "Rust service, Postgres metadata, S3-compatible blob storage, the store protocol over gRPC. Health and readiness endpoints and operational metrics in Prometheus format. Docker image" (`docs/dev-phases.md:292`). [0127](0127-store-protocol.md) fixed the wire and left R4.02 "the server, its Postgres schema, object layout, how `COMPLETE` is computed, quotas, cross-repository deduplication, the signing key's storage" (decision 17). The R4.01 brief adds health and metrics (`docs/dev-tickets/phase-4/R4.01-store-protocol.md:42`). 0127 says R4.02 "chooses nothing about the wire" (`0127-store-protocol.md:352`). This record keeps every message, field, RPC and reason as they are, but it does change what some of them mean, which the Amends line names. Six `epoch` fields come to mean the repository's epoch, `TOO_MANY_SUBSCRIPTIONS` gains `bound` metadata, `UNAVAILABLE` gains `cause` metadata, and operation ids become chains (decision 8). What exists constrains it:

- **The protocol's rules are already implemented once.** `MemoryStore` (`crates/reef-store-testing/src/memory.rs` and `memory/`) serves all 13 RPCs. The conformance suite (`conformance::run`, 13 cases) passes 13 of 13 against it with its `Control` hooks (`crates/reef-store-testing/tests/conformance.rs:40-55`). Its validators, error builders, token scheme, completeness walk, fetch planners, `UpdateRefs` order of checks (`memory/refs.rs:239-411`), attestation check and subscription filter are `pub(crate)` and take `&Repo`, the in-memory struct. A second server that restated them would drift from the one the suite proves.
- **The suite drives a store through `Control`**, a synchronous in-process trait (`conformance/mod.rs:130-186`): clock, collector, snapshot and restore, frame limits, seeded operations, protected bookmarks, keepalive. Without it the hook-free assertions still run, and 9 cases pass and 4 skip (`tests/conformance.rs:57-81`); a skip is never a pass. These assertions bind the server beyond the wire:
  - The retention case removes an unreferenced object 60 s after its `retained_until` (`conformance/objects.rs:1265-1298`).
  - The subscription limit is probed with **one `read` token** over **one HTTP/2 connection** (one `Channel`, `conformance/suite.rs:211-215`). The suite opens up to 1,024 subscriptions and requires `UNAVAILABLE`, reason `TOO_MANY_SUBSCRIPTIONS`, with `limit` at least the number opened (`conformance/repository.rs:643-690`). This part runs without hooks too.
  - tonic's server sets no stream limit by default (`tonic-0.14.9/src/transport/server/mod.rs:287`). A server that sets one makes a request past it wait, not fail (checked with the locked hyper 1.12.0 and h2 0.4.20).
  - A restore raises the epoch by exactly one, and live streams end with `STORE_RESTORED` (`conformance/log.rs:440-495`, `:447`).
  - A keepalive fires on the store's clock (`log.rs:206-311`).
- **The auth seam** is `reef_api::store::auth`. It has a synchronous `Authenticator::authenticate(&str)` (`auth.rs:195-202`) and an `Authorizer::allow(&Caller, Option<&str>, Access, &str)`, which the layer calls with no repository (`auth.rs:377`). It has `ScopeAuthorizer` and `AuthLayer`, which fails closed: "a gRPC health, reflection or metrics service … must be declared in the access tables or mounted outside `AuthLayer`" (`auth.rs:15-20`).
- **The daemon's conventions**:
  - tonic 0.14 with tower layers and no interceptors (`crates/reef-daemon/src/server.rs:233-246`);
  - rustls on ring, never aws-lc or OpenSSL (`Cargo.toml:127-128`; `crates/reef-testing/tests/crate_graph.rs:80`, `:378`);
  - ADR [0009](0009-error-and-logging-conventions.md)'s logging over `reef_client::logging::stderr_layer` (`crates/reef-client/src/logging.rs:176`);
  - `config.toml` with `deny_unknown_fields` and a `KEYS` table ([0013](0013-daemon-state-directory-and-configuration.md); `crates/reef-daemon/src/config.rs:93`);
  - SQL migrations as an `include_str!` list, reserved per ticket, with an unknown migration refused (`crates/reef-daemon/src/db/mod.rs:110-139`, `:749-764`);
  - `reef-broker`, which "the store's producer uses … unchanged" (0127 decision 13; [0038](0038-subscription-broker.md) decision 6);
  - SIGTERM handled in `run.rs:94` and `:113`, then a cancellation token and a grace period (`crates/reef-daemon/src/daemon.rs:103-124`);
  - a rationale comment on every workspace dependency (`Cargo.toml:124-131`).
- **The crate graph.** `crate_graph`'s walk follows normal and build edges over `cargo metadata --all-features` (`crate_graph.rs:510-568`). `reef-api` already reaches tonic, hyper, `hyper-util`, h2, axum, tower and tokio through tonic's default `transport` feature. It does not reach rustls, `tokio-rustls`, `rcgen` or `quick-xml`; this was checked on the resolve graph of `143a5191`. `reef-shell`, `reef-store-testing` and `reef-testing` are `publish = false`. Every other member may be published.
- **Design**:
  - "Blobs and operations are immutable and content-addressed; metadata in Postgres references them by hash. The rule is blobs first, then metadata … Garbage collection must never delete a blob younger than the backup retention window … The retention window is a store setting and GC reads it" (`docs/design.md:228`).
  - "A store's own signing identity, used at landing, is the one key that must be backed up alongside the metadata" (`:234`).
  - "Everything is keyed by repository and there are no cross-repository transactions … the API tier is stateless" (`:238`).
  - Fan-out needs "a broker between the operation log and the connections, not database notifications" (`:241`).
- **Dependencies**:
  - No Postgres, S3, metrics or health crate is in `Cargo.lock`.
  - `deny.toml` allows Apache-2.0 (with or without LLVM-exception), MIT, BSD-2/3, ISC, Zlib, MPL-2.0, Unicode-3.0, CC0, and crates.io only.
  - CI runs no service containers.
  - The self-hosted Mac's sandbox blocks `localhost:5432` (`scripts/mac-runner.sh:30-33`), and its jobs use no Docker.

## Decision

1. **Three crates: a shared protocol core, the reference server over it, and the server.** Every rule of the protocol that needs no storage is implemented once, in `reef-store-core`. Both `MemoryStore` and the server drive it.
   - **`reef-store-core`** (new, publishable) holds:
     - limits, validators, error builders, and page and resume tokens;
     - object verification, the edge rules of completeness, and the closure walk;
     - the `UpdateRefs` decision procedure in 0127's order;
     - fetch planners and frame packing;
     - subscription start and live checks;
     - the attestation check and witness merge;
     - `NotImplementedLayer`.

     Its walkers are sans-IO state machines. The caller answers "the rows of these ids" from a `HashMap` (MemoryStore) or from one `SELECT … = ANY($1)` per round (the server), so one walk serves both a synchronous map and batched async SQL. Its Reef edges are `reef-api`, `reef-objects` and `reef-evidence` (feature `sigstore`).
   - **What moves** from `reef-store-testing` into the core, made `pub`:
     - `memory.rs:49-87`, the limits, as `reef_store_core::limits`. The suite keeps its own restated copy in `conformance/limits.rs`, deliberately.
     - `memory.rs:103-187`: `RefKey`, `is_repository_name`, `is_bookmark_ref`, `is_lower_hex`, `parse_object_id`.
     - `memory.rs:892-1010`: `hash_hex`, `fingerprint`, tokens, `failure` and the error builders, and `page_size`.
     - `memory/objects.rs:129-260`, the walk, rewritten as `ClosureWalk` over `Facts` and `Expect`. With it go the part rules of `apply_part` (`:389-472`) and the request checks of `put_objects` (`:476-559`).
     - `memory/refs.rs:17-35`, `:101-143`, and the six steps of `:146-411`, as `RefPlan`.
     - `memory/fetch.rs:133-604`, as `CommitPlanner` and `TreeWalker`.
     - `memory/log.rs:71-91`, and the start checks of `:231-275`.
     - `memory/attest.rs:24-266`.

     `MemoryStore` keeps its `Data` behind one lock, its own TLS, and its `Control` impl, and becomes an adapter over the core. It gains four behaviours from the move, each opaque to the suite:
     - an operation id that is the hex of the log's hash chain (decision 8), and attestation chains;
     - `RefState.owner_token_id` filled (it is empty today, `memory/refs.rs:83-84`);
     - keyset page tokens;
     - `NOT_IMPLEMENTED` on declared `reef.api.v1` paths.

     `MemoryStoreBuilder::unreferenced_object_quota(n)` is new, and off by default. It refuses `PutObjects` with `RESOURCE_EXHAUSTED`, `limit` `unanchored_objects`, while more than `n` stored objects are reached by no ref. R4.03's push test runs against it (decision 10).

     `conformance` gains `run_only(&Endpoint, &Tokens, &Options, &[&str])`, so a partly built server runs the cases it serves.
   - **`reef-store`** (new, publishable, binary `reef-store`) is the server.
     - Its Reef edges are `reef-api`, `reef-broker`, `reef-client` (for `logging` only), `reef-error`, `reef-evidence`, `reef-objects` and `reef-store-core`.
     - It links no jj-lib, `reef-lib`, `reef-pack`, `rusqlite` or `reef-daemon`.
     - It joins `tls_is_ring_only`'s roots, so aws-lc and OpenSSL stay out of its graph whatever features are on.
   - **Publishing.** Both new crates stay publishable, so no shipped path may reach an unpublished crate.
     - `reef-store`'s `testing` feature is `testing = []`. It turns on only `reef-store`'s own test modules (`ManualClock`, `Knobs`, `Hooks`, `FsBucket` and `FaultBucket`) and names no dependency.
     - The `impl Control` lives in `crates/reef-store/tests/support/control.rs`.
     - Its two dev-dependencies are path-only, with no `version`, so `cargo package` strips them: `reef-store-testing = { path = "../reef-store-testing" }` and the self dev-dependency `reef-store = { path = ".", features = ["testing"] }`.
     - This departs from the daemon's pattern. The daemon's `testing` feature names the unpublished `reef-testing`, and its own comment says that blocks publishing (`crates/reef-daemon/Cargo.toml:42-44`).
   - **The `crate_graph` rules** (`crates/reef-testing/tests/crate_graph.rs`). `MEMBERS` goes from 17 to 19.
     - `crate_edges` pins `reef-store-core` to `[reef-api, reef-evidence, reef-objects]` and `reef-store` to the seven edges above. It pins `reef-store-testing` to `[reef-api, reef-evidence, reef-objects, reef-store-core]`.
     - `reef_store_core_links_no_storage_tls_or_jj` runs `assert_unreachable_but(core, NOT_IN_STORE_CORE, &["reef-api", "reef-error", "reef-evidence", "reef-objects"])`.
       - `NOT_IN_STORE_CORE` is the six jj crates, `reef-lib`, `reef-daemon`, `reef-pack`, `reef-broker`, `reef-client`, `rusqlite`, `gix`, `tokio-postgres`, `postgres-protocol`, `deadpool-postgres`, `prometheus-client`, `rustls`, `tokio-rustls`, `rcgen` and `quick-xml`.
       - It names none of what the core's `reef-api` edge already reaches (tonic, hyper, `hyper-util`, h2, axum, tower, tokio).
       - `reef-error` is allowed because `reef-objects` and `reef-evidence` reach it.
     - `reef_store_links_no_jj_or_daemon` forbids, on normal and build edges, the six jj crates, `reef-lib`, `reef-daemon`, `reef-pack`, `rusqlite`, `gix`, `reef-store-testing` and `reef-testing`.
     - `store_crates_reach_no_unpublished_crate` walks `reef-store-core` and `reef-store` and fails on any package whose metadata `publish` is `[]`.
     - `tls_is_ring_only` gains the roots `reef-store-core` and `reef-store`.
   - **New dependencies.** Each has a rationale comment in the workspace `Cargo.toml`, as every dependency there does (`Cargo.toml:124-131`):
     - `tokio-postgres` 0.7 (MIT OR Apache-2.0), which brings `postgres-protocol`, `postgres-types`, `fallible-iterator` 0.2, `phf`, `stringprep`, `hmac`, `md-5` and `whoami`;
     - `deadpool-postgres` 0.14 with `deadpool` (MIT OR Apache-2.0);
     - `prometheus-client` 0.23 (Apache-2.0 OR MIT), which brings `dtoa`.

     None of these is in the local registry cache, so their licenses and transitive lists are as published, unverified here. The PR that adds each runs `just deny` as an acceptance test. The `multiple-versions` warnings it adds (`fallible-iterator`, `sha2`, `rand`) are accepted, as the existing duplicates are.
   - **No S3 or HTTP client crate is added.** The S3 client is five operations signed with SigV4 over `ring::hmac` and `ring::digest`. It is sent with `hyper-util`'s legacy client (already locked, with features `client-legacy` and `http1`) over `tokio-rustls`. Responses are read by `quick-xml` 0.42 (MIT, already locked).
     - `reqwest` is rejected on checked evidence: its `rustls` feature enables `__rustls-aws-lc-rs`, and it depends on `url` unconditionally (`reqwest-0.13.5/Cargo.toml:169-173`, `:231`). `url` is not in `Cargo.lock`.
     - Postgres TLS is a `tokio_postgres::tls::MakeTlsConnect` over `tokio-rustls`, not an adapter crate.

2. **One process type, stateless across replicas; everything durable is in Postgres or the bucket.** `reef-store serve` runs the gRPC listener, the ops listener, the log feed, the collector's scheduler, and the token and key caches. Any number of replicas share one database and one bucket prefix, and none holds state another needs.

   | State | Owner (only writer) | Where |
   | --- | --- | --- |
   | Repositories and their blocks, refs, the log and its chain, sequences, attestations, witnesses, object rows and states, partial uploads, segments, usage counters, collector state, ledger marks, tokens, signing and TLS keys (sealed), the store id and owner generation, the epoch, the retention window | `reef_store::db` (`Metadata`), the only code that issues SQL | Postgres |
   | Verified object bytes, the ledger keys, `meta/owner` (the fence), `meta/epoch` (the marker) | `reef_store::bucket`, written only by the owner (decision 8) | the bucket |
   | Broker rings, the subscription and stream registries, the token and key caches, when the owner generation last advanced, semaphores | the replica | memory, rebuilt at start |
   | The key-encryption keys (KEKs), TLS files, credentials | the operator | files named in `config.toml` |

   Subcommands:
   - `serve`;
   - `migrate`;
   - `init [--create-kek]`, which migrates, writes `store_meta` and creates the ownership record (decision 8), and generates the signing key. It creates a KEK file only with `--create-kek`, because the KEK is one secret shared by every replica (decision 11).
   - `token create|list|revoke`;
   - `key rotate|rewrap`;
   - `retention set <duration>`;
   - `restore-finish [--takeover <owner_id> [--force]] [--same-history] [--epoch-at-least N]`, `repo-reset <repo>`, `blocks`, `staging forget <repo> <push-id>`, `sweep-unknown --after <time> --owner <owner_id>` and `bucket audit` (decision 8);
   - `quota set <repo> [--unanchored-objects N] [--unanchored-bytes N] [--unanchored-edge-bytes N]` (decision 10);
   - `pin`, which prints the SPKI pin;
   - `health`, which GETs the ops `/readyz` for Docker's `HEALTHCHECK`.

   The CLI subcommands that write talk to Postgres directly. No RPC issues tokens: 0127 decision 4 makes tokens store-issued and adds no RPC.

3. **Postgres: READ COMMITTED, explicit locks in one order, no bucket request under a lock, a migration runner of Reef's own.** Postgres 16 or later. Every request transaction is READ COMMITTED, and correctness comes from locks, never from serializable retries. The locks are always taken in this order:
   1. **The repository's fence.** Every transaction that inserts objects, extends `retained_until`, sets `complete` or `anchored`, or moves refs takes `pg_advisory_xact_lock_shared(repo_id)`. The collector takes `pg_advisory_xact_lock(repo_id)` (exclusive), one batch at a time (decision 10).
   2. **The repository's log lock**, `SELECT … FROM log_heads WHERE repo_id = $1 FOR UPDATE`, held by every writer of refs or the log. Or its **attestation lock**, the same on `attestation_heads`.
   3. **Row locks** on `objects`, `partial_uploads` and `segments`.
   4. **The caller's `repo_usage` stripe row.**

   Within a level, rows are locked and written in ascending key order. Every multi-row `INSERT`, `UPDATE` and `FOR UPDATE` names its ids sorted. A deadlock (`40P01`) or serialization failure (`40001`) still answers `UNAVAILABLE` with `retry_after_ms` 100. Without the sorted order, two `PutObjects` calls with overlapping new ids deadlock (verified on PostgreSQL 14).
   - **No transaction that holds the fence or the log lock waits on the bucket.** Every bucket request runs before the transaction that names its result, or after that transaction commits. This rule bounds how long one repository's writers wait for each other.
   - **Snapshots.** A statement after a lock sees every commit made before it, because READ COMMITTED takes a snapshot per statement. So the holder of the log lock reads the refs its predecessor wrote.
   - **Timeouts.** Each pooled connection sets `statement_timeout = 10s`, `lock_timeout = 2s`, `idle_in_transaction_session_timeout = 30s` and `synchronous_commit = on`. A lock timeout answers `UNAVAILABLE` with `retry_after_ms` 100, which clients retry (0127 decision 12). The collector and the heartbeat set their own timeouts.
   - **A commit is never cancelled.** A commit waiting on a synchronous standby has happened locally, so a cancelled wait would let the store answer, and show, a write the standby does not hold. Postgres does not arm `statement_timeout` while a `COMMIT` waits (seen on Postgres 19, in both protocols). A cancel request or `pg_cancel_backend` ends the wait, and Postgres then answers with success and a warning; so does emptying `synchronous_standby_names` and reloading, for every waiting commit and with no warning. The store sends no cancel request, and nothing else may (the amendment of 2026-12-29 for PR 2b, "What the fence assumes about the database"). Every write transaction still runs `SET LOCAL statement_timeout = 0` before its `COMMIT`, because Postgres's documentation promises no such order: it says the timeout runs until the server completes a command. A synchronous standby that stops answering therefore stalls writes; that is the deployment's replication choice, and R4.18's reference deployment documents it.
   - **Time.** Every timestamp the store writes is the server's `Clock` passed as a parameter, never `now()`, so a test clock drives retention, `recorded_at` and `added_at`. The migration inserts no row; `init` writes `store_meta`.
   - **Advisory-lock keys.** The single-key advisory space holds only repository ids. The two-key form `(0x52454546, n)` holds the store-wide locks:
     - 1 is the migration lock, held for the transaction;
     - 2 is first-start initialization, held for the transaction;
     - 3 is the ownership heartbeat and `restore-finish`: a session lock on a dedicated connection, with no transaction held across bucket requests (decision 8).
   - **Migrations** are `crates/reef-store/src/db/migrations/NNNN_name.sql`, listed in `MIGRATIONS: &[(&str, &str)]` by `include_str!` as the daemon's are.
     - Each is applied in its own transaction under the migration lock, and recorded in `schema_migrations(version int PRIMARY KEY, name text, digest text, applied_at timestamptz)`, which the runner creates.
     - At start, a database holding a version this build does not list is refused ("database is newer than this reef-store", exit 1, as the daemon's `TooNew` is).
     - A listed migration whose recorded blake3 digest differs from the file is refused too. The unit test `migrate::merged_migrations_are_unchanged` compares each file with `MIGRATION_DIGESTS`. The daemon's convention states this but does not enforce it (`0056_store_remotes.sql:1-6`).
     - Migrations within a release are additive, so a replica of the previous build keeps serving on the newer schema during a rolling upgrade.
     - Numbers are reserved per ticket, and gaps are allowed: R4.02 0001 to 0009, R4.07 0010s, R4.08 0020s, R4.09 0030s, R4.11 0040s, R4.12 0050s, R4.13 0060s, R4.18 0070s, R4.19 0080s.
     - `serve` migrates at start unless `database.migrate_on_start = false`.
   - **Roles and poolers.**
     - The store's database role needs no superuser or replication privilege; CI runs it as a plain owner role (decision 17).
     - A transaction-mode connection pooler is unsupported: the feed's `LISTEN` and the heartbeat's session lock need a session.

4. **The schema.** Repository-scoped tables lead with `repo_id`, the 16-hex wire id held as a `bigint` (the same 64 bits, two's complement), so a repository's rows move together (R4.19). No statement spans two repositories. The global tables are `store_meta`, `signing_keys`, `tls_identity`, `tokens`, and the name index in `repositories`. Migration `0001_store.sql`:

   ```sql
   CREATE TABLE store_meta (                             -- one row, written by init (decision 8)
       id                       smallint PRIMARY KEY CHECK (id = 1),
       store_id                 bytea NOT NULL CHECK (length(store_id) = 16),   -- also in meta/owner
       owner_id                 bytea NOT NULL CHECK (length(owner_id) = 16),   -- this database's fence identity
       owner_generation         bigint NOT NULL,                                -- advanced by the heartbeat
       owner_pending_generation bigint,                                         -- set before the record's PUT
       owner_pending_write_id   bytea CHECK (length(owner_pending_write_id) = 16),
       epoch                    bigint NOT NULL CHECK (epoch >= 1),   -- the store's floor; GetStoreInfo reports it
       retention_window_secs    bigint NOT NULL CHECK (retention_window_secs >= 86400),
       retention_pending_secs   bigint CHECK (retention_pending_secs >= 86400), -- a reduction waiting out the old window
       retention_pending_at     timestamptz,
       created_at               timestamptz NOT NULL
   );

   CREATE TABLE signing_keys (
       key_id       text PRIMARY KEY CHECK (key_id ~ '^[0-9a-f]{64}$'),  -- SHA-256 of public_key
       public_key   bytea NOT NULL,                                       -- DER SubjectPublicKeyInfo, ed25519
       sealed_pkcs8 bytea NOT NULL,                                       -- nonce || AES-256-GCM(PKCS#8 PEM), AAD key_id
       kek_id       text NOT NULL,                                        -- first 16 hex of blake3(KEK)
       created_at   timestamptz NOT NULL,
       retired_at   timestamptz
   );
   CREATE UNIQUE INDEX signing_keys_one_current ON signing_keys ((true)) WHERE retired_at IS NULL;

   CREATE TABLE tls_identity (                 -- the generated certificate's key, when no files are configured
       id           smallint PRIMARY KEY CHECK (id = 1),
       sealed_pkcs8 bytea NOT NULL,
       kek_id       text NOT NULL,
       certificate  bytea NOT NULL,             -- DER, re-issued over the same key
       not_after    timestamptz NOT NULL
   );

   CREATE TABLE tokens (
       token_id      text PRIMARY KEY CHECK (token_id ~ '^[0-9a-f]{16}$'),
       secret_digest bytea NOT NULL CHECK (length(secret_digest) = 32),  -- blake3(secret), 0049 decision 5
       scope         text NOT NULL CHECK (scope IN ('read', 'write', 'admin')),
       label         text NOT NULL,
       created_at    timestamptz NOT NULL,
       expires_at    timestamptz,
       revoked_at    timestamptz
   );

   CREATE TABLE repositories (
       repo_id          bigint PRIMARY KEY,
       name             text COLLATE "C" NOT NULL UNIQUE,
       object_format    integer NOT NULL CHECK (object_format = 1),
       default_bookmark text COLLATE "C" NOT NULL,
       created_at       timestamptz NOT NULL,
       epoch            bigint NOT NULL CHECK (epoch >= 1),   -- the repository's epoch (decision 8)
       quota_unanchored_objects    bigint,                    -- per-repository overrides; NULL is the configured default
       quota_unanchored_bytes      bigint,
       quota_unanchored_edge_bytes bigint,
       blocked_at       timestamptz,       -- set when a ledger key holds another history (decision 8)
       blocked_kind     smallint,          -- 1 log, 2 attestations
       blocked_epoch    bigint,
       blocked_sequence bigint
   );
   CREATE TABLE repo_usage (                             -- exact, in the write path; 16 stripes so writers do not queue on one row
       repo_id               bigint NOT NULL REFERENCES repositories,
       stripe                smallint NOT NULL CHECK (stripe BETWEEN 0 AND 15),
       unanchored_bytes      bigint NOT NULL DEFAULT 0,
       unanchored_objects    bigint NOT NULL DEFAULT 0,
       unanchored_edge_bytes bigint NOT NULL DEFAULT 0,
       partial_bytes         bigint NOT NULL DEFAULT 0,
       PRIMARY KEY (repo_id, stripe)
   );
   CREATE TABLE log_heads (                              -- the log lock's row
       repo_id       bigint PRIMARY KEY REFERENCES repositories,
       head_sequence bigint NOT NULL CHECK (head_sequence >= 1),
       chain         bytea NOT NULL CHECK (length(chain) = 32)   -- the hash chain at the head
   );
   CREATE TABLE attestation_heads (                      -- the attestation lock's row
       repo_id              bigint PRIMARY KEY REFERENCES repositories,
       attestation_sequence bigint NOT NULL CHECK (attestation_sequence >= 0),
       chain                bytea NOT NULL CHECK (length(chain) = 32)   -- 32 zero bytes before the first
   );
   CREATE TABLE ledger_heads (                           -- the highest position of each kind this database has seen keyed (decision 8)
       repo_id              bigint PRIMARY KEY REFERENCES repositories,
       log_sequence         bigint NOT NULL DEFAULT 0,
       log_chain            bytea,                              -- the chain at log_sequence when it was keyed
       attestation_sequence bigint NOT NULL DEFAULT 0,
       attestation_chain    bytea
   );

   CREATE TABLE operations (
       repo_id     bigint NOT NULL REFERENCES repositories,
       sequence    bigint NOT NULL CHECK (sequence >= 1),
       id          text NOT NULL CHECK (id ~ '^[0-9a-f]{64}$'),  -- hex of the hash chain at this operation
       kind        smallint NOT NULL,                    -- StoreOperationKind
       recorded_at timestamptz NOT NULL,
       body        bytea NOT NULL,                       -- prost encoding of v1::StoreOperation, as returned
       PRIMARY KEY (repo_id, sequence)
   );

   CREATE TABLE refs (
       repo_id           bigint NOT NULL REFERENCES repositories,
       kind              smallint NOT NULL CHECK (kind IN (1, 2)),   -- 1 bookmark, 2 change id: RefKey's order
       name              text COLLATE "C" NOT NULL,                  -- C: Rust's byte order, for keyset pages
       commit_id         bytea NOT NULL CHECK (length(commit_id) = 32),
       visibility        smallint NOT NULL CHECK (visibility IN (1, 2)),
       owner_token_id    text NOT NULL,                              -- the creating caller, kept on update
       owner_identity_id text NOT NULL DEFAULT '',                   -- empty until R4.09
       updated_sequence  bigint NOT NULL,
       PRIMARY KEY (repo_id, kind, name),
       CHECK (kind = 2 OR visibility = 1)
   );
   CREATE TABLE protected_bookmarks (                    -- read by UpdateRefs step 5; written by R4.11 (and the test hooks)
       repo_id  bigint NOT NULL REFERENCES repositories,
       bookmark text COLLATE "C" NOT NULL,
       PRIMARY KEY (repo_id, bookmark)
   );

   CREATE TABLE segments (                               -- one bucket object of verified encodings
       repo_id    bigint NOT NULL REFERENCES repositories,
       segment_id bytea NOT NULL CHECK (length(segment_id) = 16),
       state      smallint NOT NULL CHECK (state IN (0, 1, 2)),   -- 0 pending (before its PUT), 1 live, 2 dead
       bytes      bigint NOT NULL,
       live       integer NOT NULL CHECK (live >= 0),    -- object rows naming it
       live_bytes bigint NOT NULL CHECK (live_bytes >= 0),
       created_at timestamptz NOT NULL,
       dead_at    timestamptz,
       PRIMARY KEY (repo_id, segment_id),
       CHECK ((state = 2) = (dead_at IS NOT NULL)),
       CHECK ((state = 1) = (live > 0))
   );
   CREATE INDEX segments_pending ON segments (repo_id, created_at) WHERE state = 0;
   CREATE INDEX segments_dead ON segments (repo_id, dead_at) WHERE state = 2;

   CREATE TABLE objects (
       repo_id        bigint NOT NULL,
       object_id      bytea NOT NULL CHECK (length(object_id) = 32),
       kind           smallint NOT NULL CHECK (kind BETWEEN 1 AND 5),
       size           integer NOT NULL CHECK (size BETWEEN 1 AND 16777216),  -- encoding length
       content_size   bigint,        -- a blob's length, a chunk list's total_size
       level          smallint,      -- a chunk list's level
       change_id      bytea,         -- a commit's, 16 bytes
       parent_count   smallint,      -- a commit's stored parents: the first parent_count ids of edges
       generation     bigint,        -- a commit's, set when it becomes complete
       edges          bytea,         -- 32-byte ids in references() order, ROOT_COMMIT and EMPTY_TREE dropped; NULL for blobs and symlinks
       segment_id     bytea NOT NULL,
       segment_offset integer NOT NULL CHECK (segment_offset >= 0),
       complete       boolean NOT NULL,
       anchored       boolean NOT NULL DEFAULT false,
       retained_until timestamptz NOT NULL,
       created_at     timestamptz NOT NULL,
       PRIMARY KEY (repo_id, object_id),
       FOREIGN KEY (repo_id, segment_id) REFERENCES segments,
       CHECK (NOT anchored OR complete)
   );
   CREATE INDEX objects_unanchored ON objects (repo_id, object_id) WHERE NOT anchored;

   CREATE TABLE partial_uploads (                        -- per caller: 0127 decision 7
       repo_id        bigint NOT NULL REFERENCES repositories,
       token_id       text NOT NULL,
       object_id      bytea NOT NULL CHECK (length(object_id) = 32),
       size           bigint NOT NULL CHECK (size > 1048576 AND size <= 16777216),
       received       bigint NOT NULL CHECK (received >= 0 AND received < size),
       retained_until timestamptz NOT NULL,
       PRIMARY KEY (repo_id, token_id, object_id)
   );
   CREATE TABLE partial_parts (
       repo_id     bigint NOT NULL,
       token_id    text NOT NULL,
       object_id   bytea NOT NULL,
       part_offset bigint NOT NULL CHECK (part_offset % 1048576 = 0),
       data        bytea NOT NULL,
       PRIMARY KEY (repo_id, token_id, object_id, part_offset),
       FOREIGN KEY (repo_id, token_id, object_id) REFERENCES partial_uploads ON DELETE CASCADE
   );
   ALTER TABLE partial_parts ALTER COLUMN data SET STORAGE EXTERNAL;

   CREATE TABLE attestations (
       repo_id           bigint NOT NULL REFERENCES repositories,
       attestation_id    text NOT NULL CHECK (attestation_id ~ '^[0-9a-f]{64}$'),
       sequence          bigint NOT NULL,               -- new when a witness is gained
       added_at          timestamptz NOT NULL,
       envelope          bytea NOT NULL,                -- canonical bytes, never re-encoded
       public_key        bytea NOT NULL,
       certificate       bytea NOT NULL,
       issuer_public_key bytea NOT NULL,
       subject_key       text NOT NULL,
       subject_hex       text NOT NULL,
       predicate_type    text NOT NULL,
       chain             bytea NOT NULL CHECK (length(chain) = 32),  -- the attestation chain at this row's sequence
       PRIMARY KEY (repo_id, attestation_id),
       UNIQUE (repo_id, sequence)
   );
   CREATE INDEX attestations_subject ON attestations (repo_id, subject_key, subject_hex, sequence);
   CREATE INDEX attestations_predicate ON attestations (repo_id, predicate_type, sequence);
   CREATE TABLE attestation_witnesses (
       repo_id        bigint NOT NULL,
       attestation_id text NOT NULL,
       key_id         text NOT NULL CHECK (key_id ~ '^[0-9a-f]{64}$'),    -- computed from public_key, never claimed
       position       smallint NOT NULL CHECK (position BETWEEN 0 AND 15), -- arrival order: 16 at most, structurally
       envelope       bytea NOT NULL,
       public_key     bytea NOT NULL,
       PRIMARY KEY (repo_id, attestation_id, key_id),
       UNIQUE (repo_id, attestation_id, position),
       FOREIGN KEY (repo_id, attestation_id) REFERENCES attestations ON DELETE CASCADE
   );
   CREATE TABLE attestation_changes (
       repo_id        bigint NOT NULL,
       attestation_id text NOT NULL,
       change_id      text COLLATE "C" NOT NULL,
       PRIMARY KEY (repo_id, attestation_id, change_id),
       FOREIGN KEY (repo_id, attestation_id) REFERENCES attestations ON DELETE CASCADE
   );
   CREATE INDEX attestation_changes_by_change ON attestation_changes (repo_id, change_id);

   CREATE TABLE gc_state (
       repo_id         bigint PRIMARY KEY REFERENCES repositories,
       next_run_at     timestamptz NOT NULL,
       next_orphans_at timestamptz NOT NULL,
       lease_owner     text,
       lease_until     timestamptz,
       last_run_at     timestamptz,
       last_deleted    bigint NOT NULL DEFAULT 0
   );
   CREATE TABLE staging_pushes (                         -- what each reef/push/* bookmark's steps anchored (decision 10)
       repo_id      bigint NOT NULL REFERENCES repositories,
       bookmark     text COLLATE "C" NOT NULL CHECK (bookmark LIKE 'reef/push/%'),
       objects      bigint NOT NULL DEFAULT 0,
       bytes        bigint NOT NULL DEFAULT 0,
       edge_bytes   bigint NOT NULL DEFAULT 0,
       tip          bytea NOT NULL CHECK (length(tip) = 32),   -- the commit the staging bookmark last named
       last_step_at timestamptz NOT NULL,
       expired_at   timestamptz,                               -- set at expiry; only expired rows count against the quota
       PRIMARY KEY (repo_id, bookmark)
   );
   CREATE TABLE gc_resurrected (                         -- each touch of a collectable object: the touched object's id (decision 10);
                                                         -- its sequence keeps CACHE 1, so ids are allocated in time order
       id        bigserial PRIMARY KEY,
       repo_id   bigint NOT NULL,
       object_id bytea NOT NULL
   );
   CREATE INDEX gc_resurrected_by_repo ON gc_resurrected (repo_id, id);
   ```

   - No subscription state is persisted. A subscription is a cursor in one replica's memory, and a reconnecting reader names its own `after_sequence` (0127 decision 13).
   - The retention window is in `store_meta`, not in each replica's file, so every replica and every backup agree on it. Its `CHECK` is 0127 decision 7's 24-hour floor.
   - `gc_resurrected.id` is a Postgres sequence, so its values are assigned at insert, not at commit, and can commit out of order. The collector therefore never trusts a high-water mark taken outside the exclusive fence (decision 10).

5. **The bucket holds verified encodings in segments, the ledger, and the ownership fence, under one prefix.**
   - **Keys.** `prefix` is a configured string, so one bucket can hold several stores or test runs:
     - segments: `{prefix}r/{repo_id:016x}/s/{segment_id:032x}`;
     - the ledger: `{prefix}l/{repo_id:016x}/{log|att}/{epoch:016x}/{sequence:016x}`, whose body is the 32-byte chain at that position (decision 8);
     - `{prefix}meta/owner` (the ownership fence) and `{prefix}meta/epoch` (the epoch marker), both JSON with a `write_id`, written only conditionally (decision 8);
     - `{prefix}trash/{yyyy-mm-dd}/…`, where `sweep-unknown` moves keys (decision 8);
     - `{prefix}r/{repo_id:016x}/a/`, reserved for artifact bytes (R4.07).
   - **A segment** is either the concatenation of the canonical encodings that one `PutObjects` call newly stores, at most 3 MiB, or one assembled object over 1 MiB. It has no header; `objects` holds each object's `segment_id`, `segment_offset` and `size`.
     - Its id is 128 random bits from `ring::rand::SystemRandom`, so no key is ever written twice and a collected key is never re-created.
     - Its row is inserted as `pending` (state 0), in its own short transaction, *before* its PUT. The transaction that commits the call makes it `live`.
     - One `PutObjects` call costs at most one bucket PUT, and an object read is a ranged GET.
   - **Not deduplicated across repositories.** Each repository's bytes are its own:
     - `CheckObjects` cannot reveal another repository's objects by any path (0127 decision 7);
     - a repository's rows and keys move as a unit when R4.19 shards;
     - the collector never reasons across repositories.

     Within a repository an object is stored once: a call writes only the ids that were absent when it began.
   - **Not compressed at rest.** Encodings are stored as sent, so a ranged GET returns an object. Per-object compression is an additive column if R4.19 measures a need.
   - **Integrity.** Every PUT signs the payload's SHA-256 in `x-amz-content-sha256`, so the bucket refuses a body corrupted in transit. Every read hashes each object again (`ObjectId::of`) before it is sent or decoded. On a mismatch:
     - it is logged at `error` and counted in `reef_store_bucket_corrupt_total`;
     - the object is listed in `missing_ids` as an object the store lacks (0127 decision 15);
     - it is never sent.
   - **Visible only after verification.**
     - A whole object is hashed and decoded (`reef_store_core::objects::verify`) before anything is written.
     - Its bytes reach the bucket before any row names them.
     - Its row is inserted in the transaction that makes its segment `live`.

     A reader finds an object only through its row, so an object is `MISSING` until its verified bytes are durable and its row committed. A crash between the PUT and the commit leaves a `pending` segment, which the orphan sweep removes (decision 10).
   - **Large objects and parts.** Only a tree or a commit can exceed 1 MiB (0127 decision 6), so partial uploads are rare.
     - A caller's received bytes are rows of `partial_parts` in Postgres, keyed by (repository, token id, object id), one row per 1 MiB part. `partial_uploads.received` is that caller's.
     - S3 multipart is not used: its parts must be at least 5 MiB, and the protocol's are 1 MiB (0127 decision 6).
     - The core's `part_step` decides each part exactly as `MemoryStore`'s `apply_part` does:
       - a probe (empty, at offset 0) extends retention and answers `received`;
       - a part not at `received` is ignored and answers `received`;
       - an appending part is stored, adding its length to the caller's `partial_bytes`;
       - a completing part is assembled with the stored parts, in offset order.
     - A completing part runs in four steps, so no lock is held across the bucket:
       1. In a fenced transaction, lock the partial row (`FOR UPDATE`), read the parts, insert a `pending` segment row, and commit.
       2. Assemble the bytes and run `verify_assembled` (they hash to the part's id and decode). Then PUT the segment.
       3. In a second fenced transaction, lock the partial row again and check that `received` is unchanged. Insert the object row (`ON CONFLICT DO NOTHING`), make the segment `live`, delete the partial, and move its bytes from `partial_bytes` to the unanchored counters.
       4. If a racing completion of the same upload won, the second transaction finds no partial and marks the segment `dead`.

       A completing part that does not verify fails the call with `OBJECT_INVALID` and deletes the caller's partial in a following transaction ("nothing of the object is kept").
     - At most 16 assemblies of up to 16 MiB run at once per replica. *(2: see the amendment of 2026-12-31.)*
   - **Reads.** `FetchObjects` and `FetchCommits` read the rows for a frame's ids and group them by segment. Ranges less than 64 KiB apart merge into one ranged GET, and at most 64 bucket requests run at once per replica. R4.02 keeps no object cache; R4.19 measures whether one is needed.
   - **Five S3 operations**: PutObject (with `If-None-Match: *` and `If-Match` for the ledger and the fence), GetObject with `Range`, HeadObject, DeleteObject, and ListObjectsV2 with `prefix`, `delimiter`, `start-after` and `max-keys`.
     - The store needs conditional PUTs, `If-None-Match: *` and `If-Match`, and every 412 is followed by a GET that recognizes the store's own write (decision 8). `serve` probes both at start, and refuses a bucket without them.
     - It also needs a ListObjectsV2 consistent with the PUTs before it (read-after-write), for `sweep-unknown` and `bucket audit`. S3 has offered this since December 2020, and MinIO does too; `init` checks it.
     - A GET sent after a PUT was answered returns it or a later one, which the lease of decision 8 rests on. `serve` and `init` refuse a bucket, or a cache before it, that answers with the object replaced.
     - The bucket itself is created by the operator; the store issues no CreateBucket.

6. **Completeness is a flag set bottom-up; anchoring marks, bottom-up and in batches, what a ref reaches.** The edge rules are 0127 decision 7's, in the core. `Expect` says what each edge requires:
   - a commit parent is a commit, and a commit tree is a tree;
   - a file entry is a blob or a chunk list of the entry's size;
   - a symlink entry is a symlink, and a tree entry is a tree;
   - a chunk-list child is fixed by its level and position, with its `child_size`.

   It is checked against a child's `Facts` (`kind`, `content_size`, `level`) by the same function `MemoryStore`'s walk uses after the extraction.
   - **On insert**, an object is `complete` when every edge's child is stored, satisfies its `Expect`, and is `complete`. The core's `batch_complete` evaluates a call's new objects children first, against the call's own objects and the stored rows of their children (one `SELECT`). Clients upload children first (0127 decision 7), so nearly every object is complete when inserted, and `UpdateRefs` reads one flag.
   - **Lazily**, an object stored incomplete is evaluated again by `ClosureWalk` when `CheckObjects` or `UpdateRefs` asks about it.
     - The walk descends only through incomplete objects, decoding each from the bucket for its `Expect`s, and records `missing` and `invalid` as `MemoryStore` does.
     - On a clean walk, it sets `complete = true` on every object it visited, in one short fenced transaction (`WHERE NOT complete`).
     - The walk itself runs in no transaction. It starts only from objects whose `retained_until` the same call has just extended, so nothing it visits can be collected while it runs (decision 10).
     - `CheckObjects` gives the walk a budget of 10,000 objects and answers `PRESENT` beyond it, which is always true of a stored object. `UpdateRefs` has no budget, since its answer must list what is missing.
   - **Monotone.** `complete` never goes back to false, because the collector never deletes a child of a surviving object (decision 10). `MemoryStore` clears its cache on collection (`memory.rs:871-890`), because its collector may delete such a child; this server's does not.
   - **Anchoring.** An object is `anchored` when a ref's target reaches it, and the anchored set is closed under edges at every commit.
     - `UpdateRefs` anchors the closure of each new target before it takes the log lock (decision 7, phase 3). It walks down from the target through objects not yet anchored and collects their post-order.
     - It then sets `anchored = true` in that order, children before parents, in transactions of at most 1,000 rows, each under the shared fence (`UPDATE objects SET anchored = true WHERE repo_id = $1 AND object_id = ANY($2) AND NOT anchored RETURNING size, edges`). In the same transaction it subtracts what was anchored from the caller's `repo_usage` stripe.
     - Every batch anchors only objects whose children are already anchored. So "an anchored object's closure is anchored" holds after every commit, not only at the end, and a first push of a large history never holds the log lock for its anchoring.
     - A call that outlives its 30 s deadline keeps the batches it committed, and its retry continues where they stopped.
     - `CHECK (NOT anchored OR complete)` holds because only complete closures are anchored.
     - Anchoring runs before the decision. A call that then fails (`REF_MOVED` is skipped by the precheck; `CHANGE_ID_MISMATCH`, `BOOKMARK_PROTECTED` or a deadline are not) leaves a complete closure anchored without a ref. That is the same exposure as a throwaway ref, and S-436 accepts it until R4.08.
     - In R4.02 an anchored object is never collected. A ref deleted or moved back leaves its old closure anchored. R4.08's draft collection removes anchors under decision 18's rule.

7. **The transactions.** Each is one Postgres transaction unless stated. The core decides; the SQL applies.
   - **Definitions used below.**
     - "Extend" means `retained_until = GREATEST(retained_until, now + max(24 h, retention window))`, through decision 10's resurrection check.
     - "The stripe" is the caller's `repo_usage` row, `stripe = blake3(token_id)[0] % 16`.
     - "Owner-only" means decision 8's fence: a replica that is not owner-valid refuses the call with `UNAVAILABLE`, metadata `cause` `not_owner`, and the call's locked statement checks `owner_generation` again *(replaced: see the amendment of 2026-12-29 for PR 2b)*.
     - "Unblocked" means the call's first statement reads the repository's block, and a blocked repository refuses it with `UNAVAILABLE`, metadata `cause` `repository_blocked` (decision 8).
   - **`CreateRepository`** (owner-only).
     - Core validation runs first; `FORMAT_UNSUPPORTED` is refused before any write.
     - `INSERT INTO repositories … ON CONFLICT (name) DO NOTHING RETURNING repo_id`. On a conflict, the existing row with the same format is `already_existed`, and another format is `REPOSITORY_EXISTS`.
     - Otherwise it inserts the repository at the store's floor epoch, `log_heads` at 1 (with the first operation's chain), `attestation_heads` at 0, `ledger_heads`, the 16 `repo_usage` stripes, `gc_state`, and the `REPOSITORY` operation at sequence 1, then commits.
     - Its answer waits for decision 8's ledger.
     - The id is 64 random bits, retried on a primary-key conflict.
   - **`CheckObjects`** (owner-only, because it extends; unblocked).
     - A fenced transaction extends the named ids, sorted, and returns `object_id, complete`. Ids not returned are `MISSING`.
     - The extension is the read. So an object the collector removes is either extended first or reported `MISSING`; it is never reported present and then collected before its `retained_until`.
     - Incomplete ids are then walked (decision 6).
   - **`PutObjects`** (owner-only, unblocked). `retained_until` comes from the extension above.
     - (a) Core validation, and `verify` of every whole object on the blocking pool. Any failure refuses the call.
     - (b) The quota. The repository's `repo_usage` sums, plus the totals of its *expired* `staging_pushes` rows (decision 10), are read with the first statement. A repository at or over any quota is refused here.
     - (c) Outside a transaction, `SELECT object_id FROM objects WHERE repo_id = $1 AND object_id = ANY($2)`. The absent ids are the ones to write.
     - (d) If any are absent: a short transaction inserts the `pending` segment row, then the segment is PUT.
     - (e) One fenced transaction:
       - the children's facts (`kind`, `content_size`, `level`, `complete`, `anchored`, `retained_until`);
       - `batch_complete`;
       - `INSERT INTO objects … ON CONFLICT DO NOTHING RETURNING object_id`, ids sorted;
       - an extension of the call's other ids;
       - the segment made `live`, with `live` and `live_bytes` set to the rows inserted. It is marked `dead` instead when a concurrent caller won every row;
       - the stripe incremented by the inserted bytes, objects and edge bytes;
       - commit.

       An id neither inserted nor extended was collected between (c) and (e). The transaction then rolls back, and the call repeats from (c) once, then answers `UNAVAILABLE` with `retry_after_ms` 100.
     - (f) Then each part, in request order, goes through decision 5's steps, each in its own transactions.
   - **`UpdateRefs`** (owner-only, unblocked), in five phases. Only phase 4 holds the log lock, and it reads no bucket.
     1. **Read, unlocked.** Core `validate` (bounds, refs, ids) runs before any SQL.
        - The first statement returns the head `h1`, the epoch, the named refs, the block and `owner_generation` `g1`. These feed `RefPlan::new` as a precheck.
        - If every update already holds, or an expectation already fails, phases 2 and 3 are skipped, and phase 4 decides.
     2. **Retain and walk.**
        - One fenced transaction extends the new targets.
        - Each target not yet `complete` is walked by `ClosureWalk` with no transaction open, and a clean walk's flags are set (decision 6).
        - The walk's `missing` and `invalid` are kept for phase 4's answer. That is the walk before the lock, and the check under it.
     3. **Anchor**, when every target is complete: bottom-up batches, each its own short fenced transaction (decision 6).
     4. **Decide and append**, in one transaction:
        - The fence, shared.
        - The log lock: `SELECT head_sequence, chain, (SELECT owner_generation FROM store_meta) FROM log_heads … FOR UPDATE`.
          - If the generation differs from `g1` or from the one the replica last saw advance, the transaction rolls back, and the call answers `UNAVAILABLE`, `cause` `not_owner`, with `retry_after_ms` 1000. So no write commits to a database other than the owner's. *(The check against `g1` and the last advance seen is replaced: see the amendment of 2026-12-29 for PR 2b.)*
          - A head below `h1` is impossible in the owner's database; it rolls back the same way.
        - The repository's epoch (`repositories.epoch`), which the operation's ledger key and the answer carry.
        - The named refs, then `RefPlan::new`:
          - step 1: every update already holds, so commit, ensure the ledger holds the head, and answer it with no operation;
          - step 2: `REF_MOVED`.
        - The new commits' `complete` and `change_id`, then `check_objects`:
          - step 3: `OBJECTS_MISSING` for any commit that is absent or not `complete`, with phase 2's `missing` and `invalid`, or the commit itself when phase 2 did not run;
          - step 4: `CHANGE_ID_MISMATCH`.
        - `protected_bookmarks` for the bookmarks the call moves, then `apply`:
          - step 5: `BOOKMARK_PROTECTED`;
          - step 6: the ref writes and the `StoreOperation` at `head + 1`.
        - The anchoring check. A target whose closure is not yet anchored (possible only when phase 1's precheck skipped phase 3) is anchored here bottom-up, if it has at most 1,000 unanchored objects. Otherwise the transaction rolls back, phase 3 runs, and phase 4 runs once more.
        - The ref writes, `UPDATE log_heads` (head and chain), `INSERT INTO operations` (its id is the new chain's hex), `SET LOCAL statement_timeout = 0`, and commit.

        The compare-and-set, the completeness check, the sequence and the log append are one transaction under one row lock per repository. So concurrent writers of one repository are linear:
        - each sees its predecessor's refs and head;
        - the log has no gap or fork;
        - a retry after a lost response finds its updates holding (0127 decision 12).
     5. **Ledger, notify, answer.** `Ledger::ensure` (decision 8) runs first. On a ledger conflict the repository is blocked, and the call answers `UNAVAILABLE`, `cause` `repository_blocked`. Then `SELECT pg_notify('reef_store', 'log <repo_id> <sequence>')` runs in its own statement, and then the call answers.
   - **`PutAttestations`** (owner-only, unblocked).
     - Core validation and the `reef-evidence` checks run on the blocking pool before any SQL: the envelope's validity as 0055 decision 7 defines it, then the certificate and each witness as 0127 decision 11 adds. One failure refuses the call.
     - Then one transaction:
       - the attestation lock, with the same generation check as `UpdateRefs` phase 4;
       - each attestation's row and witness key ids, `FOR UPDATE`, in id order;
       - core `merge`. A witness under a key already held is skipped. A 17th key is `ATTESTATION_INVALID`, `why` `witnesses`, refused in the core and again by the `position` `CHECK`;
       - the inserts, with a new `sequence` and chain for a new attestation or one that gained a witness;
       - `UPDATE attestation_heads`, and commit.
     - Then the attestation ledger, `pg_notify('reef_store', 'att <repo_id> <sequence>')`, and the answer.
     - It records no operation (0127 decision 11).
   - **Reads** (unblocked; served by non-owners too, decision 8): `GetRepository`, `ListRefs`, `ListStoreOperations`, `ListAttestations`, and the fetch streams.
     - They take no lock. They read the repository's epoch in the same statement as what they return, and call `Ledger::ensure` for any sequence they return.
     - Page tokens are the core's fingerprint of the request's filters plus a keyset cursor (the last ref key, or the last sequence). So a page is an index range, not an `OFFSET`.
     - A fetch resume token is a fingerprint plus the count of items sent. A plan over fixed want and have ids is a function of immutable objects, so the count names the same place on every replica.
   - **Op ids** are the hex of the log's chain at the operation (decision 8), computed once and stored. `MemoryStore`'s are `sha256_hex("{repo_id}:{sequence}")` today (`memory/refs.rs:396`). After a restore a sequence is reused, and an id must not name two operations; a chain names one history.

8. **Restores: three guarantees, a chained ledger in the bucket, and one owning database, fenced.**

   **What the server owes.** 0127 decision 13 already puts three checks in every client. A lower epoch is refused as `STORE_ROLLED_BACK`. So is the same epoch with a `head_sequence` below one the client accepted. A higher epoch stops the follower as `STORE_RESTORED` until an operator runs `reef repo store-reset` for that repository. A restored database that only *reads* is therefore harmless: it shows a prefix of the history, which clients judge for themselves. The server owes exactly three things more:
   - **G1.** No `(epoch, sequence)` is ever shown with two different histories, for either the log or the attestations, so a client can never accept a head that silently forks what it has seen.
   - **G2.** At any time, at most one database creates sequences, writes state to the bucket prefix (segments, ledger keys, the epoch marker, the fence), or deletes from it.
   - **G3.** A sanctioned restore raises the epoch above every epoch ever shown.

   The mechanism below gives each guarantee at its point of violation. It keeps no detector of "a database that is behind", which is the premise two rounds of review broke (the synthesis note records the history).
   - **Epochs are per repository.** A repository's epoch, `repositories.epoch`, is what every response, frame and ledger key for it carries. `store_meta.epoch` is the store's floor, which `GetStoreInfo` reports. A repository is created at the floor.
     - A store-wide raise (G3) lifts every repository to at least the new floor.
     - `reef-store repo-reset <repo>` raises one repository's epoch alone.
     - Clients already keep their epoch and head per store repository (`store_remotes`, 0128 decision 12), and `reef repo store-reset` is already per repository. So one repository's conflict costs only that repository's followers a reset. This amends 0127 decision 13's "the store's epoch" to "the repository's epoch" (see Amends).
     - **The protos' comments say so too.** These six field comments change, as the brief's PR 4 lists:
       - `repository.proto:96-97` (`GetStoreInfoResponse.epoch`, the store's floor);
       - `repository.proto:122` (`Repository.epoch`);
       - `refs.proto:149` and `:171`;
       - `log.proto:82-83` and `:97`.

       So does the subscription RPC's comment at `log.proto:39-44`, which gains `bound`. A subscription's `epoch` is the repository's, read from `ListRefs` or `GetRepository`, never from `GetStoreInfo`, and `docs/store-protocol.md` says so in its subscription paragraph.
     - **`STORE_REVISION` stays 1.** No message, field, RPC or reason changes, and `STORE_DIGESTS` hashes the descriptors without comments (`reef-api/src/lib.rs:336-340`). Reef's precedent for a comment that changes a field's meaning is #700. It rewrote `identity.proto`'s witness-time comment, from "when the daemon first witnessed the evidence (its `added_at`)" to "the row's witness time", and kept `API_REVISION` at 79. No built client depends on the old meaning: 0128 and R4.03 already keep epochs per repository.
   - **The chain (G1's content).**
     - Every operation stores `chain = blake3(previous chain ‖ the operation's encoding without its id)`; the first operation's previous chain is 32 zero bytes.
     - Its `id` is the chain's hex, so an id names one history, not one position. `log_heads.chain` holds the head's.
     - Attestations chain the same way: `attestations.chain` is the chain over `(attestation id, witness key ids)` in sequence order at the row's current sequence, and `attestation_heads.chain` holds the head's.
     - The core computes both (`reef_store_core::log::op_chain`, `attest::att_chain`), and `MemoryStore` uses the same functions.
   - **The ledger (G1's check).** Before a response, frame, notice or error metadata shows a position, the store makes sure the bucket holds the key `{prefix}l/{repo_id:016x}/{log|att}/{epoch:016x}/{sequence:016x}`, whose body is the chain at that position (`Ledger::ensure`). A position is shown in three ways: as a head (`head_sequence`, `attestation_sequence`, so a frame ensures both kinds), as the last operation of a page or frame, or as the last attestation of a page.
     - **The invariant is that every position at or below a shown position is keyed under its epoch.** A key at `p` commits to the history up to `p`, but it does not stop a *higher* position from being shown over a history that contradicts a lower key. A store must not let a client holding `(E, 105)` accept `(E, 110)` on another history. So `ensure(p)` keys every position from the mark to `p`, in ascending order, and skips none.
     - For the log, every sequence in that range exists.
     - For attestations, every *existing* sequence in it, because a sequence that a re-sequenced attestation left has no row and can never be shown again; its chain is part of every later chain.
     - In steady state each write ensures its own position, so the range is one position and one PUT, as before.
     - **The fast path.** `ledger_heads` stores, per kind, the highest position this database has seen keyed *and the chain it had there*. `ensure` returns at once only when the mark is at or above the position, and the database's chain at the mark, which is one indexed read of `operations.id` or `attestations.chain`, still equals the stored one. A hand rollback that restores the log tables but not `ledger_heads` fails that comparison, and so takes the slow path.
     - **The slow path** takes every position `q` in `(mark, p]` in ascending order, up to 16 PUTs in flight, and PUTs `q`'s key with `If-None-Match: *` and `q`'s chain, read from the database. `p` is shown only after every key in the range is created or verified, and the mark advances only over a contiguous keyed prefix. Each PUT is answered as follows:
       - **200**: the key is created, and the mark and its chain are raised.
       - **412**: it GETs the key. An equal chain means this same history was already shown: by another replica, by this store's own earlier attempt whose response was lost, or by a retry. A different chain is G1's violation. It is caught at the first position where the histories differ and were keyed, before anything above that position is shown.
       - **409** (a concurrent delete): retried.
     - **On a violation**, the repository is *blocked*: `repositories.blocked_at`, `blocked_kind`, `blocked_epoch` and `blocked_sequence` are set. Every call on it answers `UNAVAILABLE`, with metadata `cause` `repository_blocked`, until `reef-store repo-reset <repo>`, or a store-wide `restore-finish`, raises its epoch. Every other repository serves normally. `reef-store blocks` lists the blocked repositories, and `reef_store_blocked_repositories` counts them.
     - **After the block clears**, the blocked repository's operations at and above the conflict, committed in this database but never shown, are shown under its new epoch. Their ids are their chains, so they collide with no lost operation.
     - **Writers ensure after their commit**, so no lock is held across the bucket. A write whose ensure finds a conflict answers `UNAVAILABLE`, `cause` `repository_blocked`. A write whose PUT fails answers `UNAVAILABLE`; its operation is committed, and its retry finds its updates holding, ensures, and answers.
     - **Concurrent ensures** of one repository and kind on one replica share in-flight PUTs *per position*. A caller for `p` waits on the PUTs of every position in its range that another caller has in flight, and issues the rest, so no caller is answered before its whole range is keyed. Coalescing never skips a position.
     - **Every path that shows a position calls `ensure` first**: the writer before its answer and its notice (including `UpdateRefs`' already-applied answer), every read that returns a head or an operation, `TOO_FAR_BEHIND`'s `head_sequence`, and the feed before it delivers.
     - **Ledger keys are kept for the retention window plus `gc.skew_margin`, except the greatest key of each repository, kind and epoch, which is never deleted.** A restore is allowed only to a point that is within the window when `restore-finish` runs (rule 2 below), so every position it could show again was shown, and keyed, after that point. The greatest key keeps an idle repository's last shown position checkable by `--same-history`. The owner's ledger tidy deletes the rest (decision 10). A bucket lifecycle rule on `l/` cannot spare the greatest key, so it must not be used.
   - **Conditional writes are required.**
     - S3 has supported `If-None-Match: *` and `If-Match` on PutObject since 2024: 412 when the condition fails, and 409 on a racing delete (checked in its documentation). MinIO's PUT handler evaluates both headers (`checkPreconditionsPUT`, `cmd/object-handlers-common.go`).
     - `serve` probes them at start, and refuses (exit 2) a bucket that does not honour both. It PUTs a probe key with `If-None-Match: *` twice (200, then 412), then `If-Match` with a stale ETag (412) and with the current one (200).
     - There is no fallback mode. Without atomic conditional writes, two databases in a split brain both advance the fence and both create ledger keys, last writer wins, so G1 and G2 would fail silently.
   - **Every conditional PUT the store makes recognizes its own success.** A PUT can land in the bucket and still fail at the client: a timeout, a lost response, or a 500 after the write. Its retry then gets 412 from its own write. So every conditional body carries a `write_id`, 128 random bits per logical write, kept by the writer across retries. Every 412 is followed by a GET:
     - the body's `write_id` equal to the writer's means the write is its own, and it is a success;
     - otherwise the write is someone else's, and only then is it a lost race or a conflict.

     A ledger key's body is its chain, which serves as its own write id. The fence record and the epoch marker carry an explicit `write_id`.
   - **The ownership fence (G2).** `{prefix}meta/owner` is a JSON record, written only with `If-None-Match: *` (by `init`) or `If-Match: <etag>`. It holds:
     - `store_id`;
     - `owner_id`, 128 random bits chosen at each takeover;
     - `generation`;
     - `write_id`;
     - the owning database's *identity*: `system_identifier` (from `pg_control_system()`, which a non-superuser can read), the database oid, and `ownership.instance`, an operator-configured name defaulting to the configured database URL's `host:port/dbname`;
     - `heartbeat_ms`, informational only.

     *(Added to: see the amendment of 2026-12-31.)*

     `store_meta` holds `store_id`, `owner_id`, `owner_generation`, and the pending pair `owner_pending_generation` and `owner_pending_write_id`.
     - **The heartbeat.** *(Replaced: see the amendment of 2026-12-29 for PR 2b.)* One replica at a time, the holder of the session lock `(0x52454546, 3)` on a dedicated connection, advances the generation once at start and then every 10 s:
       1. Read the record and its ETag. The record must name this database: its `store_id` and `owner_id` equal the database's, its identity equals this database's identity, and its generation is the database's `owner_generation`, or that plus one with the pending `write_id` (this database's own write whose step 4 was lost). Otherwise this database is not the owner, and the replica stops advancing.
       2. Commit `owner_pending_generation = g + 1` and a fresh `owner_pending_write_id`.
       3. PUT the record with `generation = g + 1` and that `write_id`, under `If-Match`. On 412, GET: the replica's own `write_id` means the PUT landed, so go to step 4. Anything else means another database took over, so this one is not the owner, and the pending pair is cleared.
       4. Commit `owner_generation = g + 1`, and clear the pending pair.
     - **Why a copy never advances.** A copy of the database has another identity:
       - a logical restore has another `system_identifier`;
       - a database copied within one cluster has another oid;
       - a volume snapshot, base backup or clone started at another address has another `instance`.

       So a copy's heartbeat fails step 1 whether or not production is running. A failover to a standby behind the same configured address keeps all three, so the owner simply goes on advancing.
     - **Owner-valid.** *(Replaced: see the amendment of 2026-12-29 for PR 2b.)* A replica is owner-valid while it has seen `store_meta.owner_generation` advance within the last 30 s. That is measured on a clock that counts system suspend, `reef_store::clock::boot_now()`:
       - on Linux, `libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts)`;
       - on macOS, `libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts)`, Apple's suspend-counting monotonic clock, the same as `mach_continuous_time`, which libc 0.2.191 does not bind.

       `std::time::Instant` is `CLOCK_MONOTONIC` on Linux and does not count suspend, so it is not used here. A replica that has just started is owner-valid once it sees an advance: at once when it holds lock 3, and within one poll (5 s) otherwise.
     - **What needs owner-valid.** Every call that writes refuses otherwise, with `UNAVAILABLE`, metadata `cause` `not_owner`: `CreateRepository`, `CheckObjects` (it extends), `PutObjects`, `UpdateRefs` and `PutAttestations`. Every write's locked statement also reads `owner_generation`, and refuses unless it equals the replica's last seen value. So no write lands in a database other than the owner's. *(Those two sentences are replaced: see the amendment of 2026-12-29 for PR 2b.)*
     - **Bucket writes and deletes.** The collector, the bytes pass, the orphan sweep, the ledger and trash tidy, `sweep-unknown`, and every marker write require owner-valid, with at least 10 s of validity left, before each batch. A batch is at most 100 bucket requests, and abandons itself after 5 s on the same clock. So no delete is issued more than about 5 s after a validity check.
     - **What a non-owner serves.** Reads of positions whose ledger keys exist with the same chain. A non-owner never creates a ledger key, so G2 holds for the ledger too. A non-owner whose read would show an unkeyed position answers `UNAVAILABLE`, `cause` `not_owner`. A restored or copied database is a prefix of production's history, so it serves what production already showed, and refuses the rest.
     - **No overlap between owners.** *(Replaced: see the amendment of 2026-12-29 for PR 2b.)* A takeover waits 60 s without seeing the generation advance (below). An old owner stops acting 30 s after its last advance, both measured on the suspend-counting clock. The only overlap is a split brain that keeps one identity: two databases both reached at the configured address, with the same generation. Then both heartbeats race for one ETag, one wins, and the other loses owner-valid within 30 s. G1 holds even in that window, because both create ledger keys conditionally, so whichever shows a position second is blocked.
   - **`restore-finish --takeover <owner_id> [--force] [--same-history] [--epoch-at-least N]`.** It holds lock 3 for its whole run.
     1. **Takes ownership, unless this database is already the owner.**
        - Without `--takeover` it refuses, and prints the record's `owner_id`, generation and identity. `--takeover` must name that `owner_id`, so an operator cannot take over by accident or from a stale note.
        - It watches the record for 60 s, and refuses if the generation advances, printing the live owner.
        - `--force` skips the wait, because the operator asserts that the old owner is gone. *(Replaced: see the amendment of 2026-12-29 for PR 2b.)*
        - It then PUTs the record, with a new random `owner_id`, `generation + 1`, this database's identity and a `write_id`, under `If-Match` (with the 412-then-GET rule). It records the record's fields as pending in the database.
     2. **Raises the epoch, unless `--same-history`.**
        1. Read `e`, the store's floor, and `m`, the marker `{prefix}meta/epoch` (`{epoch, write_id}`), with its ETag.
        2. Compute `n = max(e, m, every repository's epoch, N - 1) + 1`.
        3. PUT the marker `n` with `If-Match`, and its own `write_id`, so a retry that finds its own write treats it as done.
        4. Run `UPDATE store_meta SET epoch = $n WHERE epoch = $e`, and `UPDATE repositories SET epoch = GREATEST(epoch, $n)`.

        A raise that loses either compare to *another* writer reads again and returns the current epoch, so two runs raise once.
     3. **`--same-history`** keeps every epoch. It is for a planned move or a failover where the operator believes nothing was lost, so daemons need no `store-reset`. It is allowed only when this database's history extends every position the bucket shows, which `restore-finish` checks first and refuses otherwise, naming the first repository that fails. For every repository and both kinds, at the repository's epoch:
        - no ledger key exists under an epoch above the repository's: `l/{repo}/{kind}/` listed with delimiter `/` names no newer epoch prefix. A database from before a `repo-reset` fails here;
        - the repository's greatest ledger key at its epoch, which the tidy never deletes, lies at or below the database's head, and holds the database's chain at its position;
        - every ledger key above the database's mark (listed with `start-after` the mark's key) does the same.

        Every position ever shown is at or below the greatest key, and the greatest key's chain commits to everything below it, so the check is complete even for keys the tidy has deleted.

        **A key means "possibly shown", not "shown".** Parallel PUTs can create keys above a conflict before the conflict returns, and a crash between a PUT and its answer leaves a key for a position nobody received. A key of another history from such a write makes `--same-history` refuse a database that could, in fact, have kept the epoch. That refusal is the safe outcome, and the recovery is an ordinary takeover with a raise.

        Then no position this database will show can contradict one already shown, which is G1. A repository that fails can still be taken over with a raise, by running without `--same-history`.
     4. **Clears every repository's block** (with a raise), commits the owner fields, and sends `epoch * <n>`. Live streams end with `STORE_RESTORED`, and writes resume once replicas see the generation advance.

     On the store's own database, which is already the owner, `restore-finish` is step 2 and step 4 only. The `Control` hook `restore` calls exactly that, after it copies the snapshot's rows back. A raised epoch is above every epoch shown, and every client stops on a higher epoch until `store-reset`, so every position the restored database shows afterwards is new to every client, and G1 holds across the restore.
   - **`reef-store repo-reset <repo>`** is owner-only, and resolves one blocked repository without touching any other.
     1. It reads the marker and computes `n = max(the repository's epoch, marker) + 1`.
     2. It PUTs the marker to at least `n`, conditionally, with a `write_id`, *before* it raises the database. A marker write that fails leaves the database unraised and the command retryable. The other order could leave the marker below an epoch clients have seen, so that a later restore to a point before the reset might not exceed it.
     3. It raises the repository's epoch to `n` (`UPDATE … WHERE epoch = $observed`), clears the block, and sends `epoch <repo_id> <n>`.

     Only that repository's followers stop with `STORE_RESTORED` and need `reef repo store-reset`.
   - **`reef-store sweep-unknown --after T --owner <owner_id>`** is a separate command, run after an operator has checked the new owner. It is owner-only, and requires the current `owner_id`.
     - It *moves*, rather than deletes, every key under `r/*/s/` modified at or after `T` that no `segments` row names: the segments a restored database lost. A move is a GET, then a PUT to `{prefix}trash/{yyyy-mm-dd}/{original key}`, then a DeleteObject.
     - It never touches `l/` or `a/`.
     - The owner's trash tidy deletes trash keys older than `gc.trash_retention` (30 days), so a mistaken sweep can be undone for a month by moving the keys back.
   - **`init`** generates `store_id` and `owner_id`, and creates the record with `If-None-Match: *` and this database's identity. It refuses when a record exists: "another store" when the record's `store_id` differs, and "already initialized" when it is the same. `serve` refuses (exit 2) a record whose `store_id` is not the database's.
   - **`reef-store bucket audit`** lists the prefix and counts, without deleting anything:
     - segment keys no row names;
     - ledger keys older than the window;
     - trash keys;
     - keys under `a/`.

     Leaks are thereby visible, and `reef_store_bucket_unnamed_keys` exports the last count.
   - **What R4.18 must keep**:
     1. Never roll back `meta/`, `l/` or `trash/` when restoring bucket versions.
     2. Restore Postgres only to a point that is within the retention window, less `gc.skew_margin`, at the moment `restore-finish` runs.
     3. End every restore with `restore-finish --takeover <owner_id>`. Choose the restore point before running it: once the new owner's orphan sweep has run, a second restore of the same store to a later point can lose bytes that were pending in the first. Run `sweep-unknown` only afterwards, as its own step.
     4. When both layers are restored, put the bucket's restore point at or after the database's, and before the database's plus the window. The store writes bytes before rows, so a copy is consistent when its rows are no newer than its bytes. design.md's "an object storage backup taken before the database backup" (`:228`) holds only for a bucket kept live, not for one restored from a snapshot taken before the database's.

     *(Rules 1, 2 and 4 are replaced: see the amendment of 2026-12-31.)*
   - **Residual**, stated in S-449 and S-453:
     - A restored database that never reaches a position the lost history showed keeps serving its own new positions to new clients. That is correct: clients that saw the lost positions refuse the lower head.
     - `--force`, and `--same-history`'s judgement that nothing was lost, are the operator's word. G1 still holds after either, because the ledger is checked at every showing.
     - **An asynchronous failover that loses the heartbeat's step-2 commit** (the pending pair), while step 3's PUT landed, leaves the database one generation behind the record, with no pending `write_id` to recognize. The replica stops advancing, and writes are refused with `not_owner`. The recovery is cheap and loses nothing: `restore-finish --takeover <owner_id> --same-history`, which raises no epoch when the bucket shows nothing was lost. The store does not accept `g + 1` without the pending `write_id`, because that would let any database carrying this identity claim the fence.
     - **`pg_control_system()` on a managed service.** Vanilla PostgreSQL 14 to 18 grants it to every role. A provider that revokes it needs `GRANT EXECUTE ON FUNCTION pg_control_system() TO <role>`, or `ownership.system_identifier` set by the operator, which `serve` then uses instead.
     - **Unverified: whether `pg_upgrade` keeps `system_identifier`.** If it does not, a major-version upgrade leaves the store a non-owner until `restore-finish --takeover <owner_id> --same-history`. R4.18's runbook says so. *(Settled: see the amendment of 2026-12-31.)*

9. **Subscriptions: one `LISTEN` per replica feeding `reef-broker`, the log as the fallback, three refusals and no hang.**
   - **The feed.** Each replica holds one dedicated Postgres connection, outside the pool, that runs `LISTEN reef_store`.
     - The payloads are `log <repo_id> <sequence>`, `att <repo_id> <sequence>`, `epoch <repo_id|*> <n>`, `tokens` and `key`.
     - For a `log` notice on a topic the broker wants, the feed reads `SELECT (SELECT epoch FROM repositories WHERE repo_id = $1), body FROM operations WHERE repo_id = $1 AND sequence > $2 ORDER BY sequence LIMIT 1000` after the ring's head, so the rows and the epoch come from one snapshot. It `append`s them to a ring of that epoch (`crates/reef-broker/src/lib.rs:432`); an epoch other than the ring's restarts the topic. A topic newly followed is `start`ed at its current head, read with the epoch in one statement (`:363`).
     - One read per write per replica serves every subscriber of that repository on it.
     - Notices are sent only after the ledger (decision 8), so a notice never names an unkeyed position.
     - Notifications are lost when the connection drops. So on reconnect, and every `subscriptions.poll_interval` (5 s), the feed reads every wanted topic's head with the epoch, and `owner_generation`, from which the replica learns whether it is owner-valid *(it does not: see the amendment of 2026-12-29 for PR 2b)*. It calls `Ledger::ensure` for a head above its ledger mark, catches up, and reloads the key cache.
     - Postgres's notification queue serializes committing notifiers. At R4.19's 10,000 operations a minute that is about 170 a second.
     - design.md's warning is against a notification per stream (`:241`); this is one listener per process.
   - **A reader** follows its repository's topic and waits on `changes_of(topic)` (`lib.rs:295`), so writes to other repositories do not wake it. It reads with `Broker::read(topic, cursor, None, 1000)` (`:500`); a `Miss` or `Unknown` reads the log table with the same query.
     - Replay is from the table, in frames of the core's `LogFramer` (1,000 operations and 1 MiB, the filters applied, gaps allowed), with `live = false`. Then live frames follow.
     - A changed attestation sequence with no new operation sends a frame of no operations, as `MemoryStore` does (`memory/log.rs:185-195`).
   - **Checks, in `MemoryStore`'s order** (`memory/log.rs:231-275`), from the core. `subscribe_start` reads the epoch and the head in one statement, never from the feed's cache:
     1. `epoch` without `after_sequence` is `INVALID_ARGUMENT`.
     2. A set epoch that differs from the repository's is `STORE_RESTORED`.
     3. More than 10,000 behind is `TOO_FAR_BEHIND`, with `head_sequence` ensured first.
     4. Admission follows.

     Before every live frame, the core's `check_live` compares the subscription's epoch with the epoch the frame's rows were read with. It ends the stream with `STORE_RESTORED` on a difference, and with `TOO_FAR_BEHIND` when the head is more than 10,000 past the cursor. A reader that pulls slowly falls out rather than pinning anything ([0038](0038-subscription-broker.md)'s rings never wait for a reader).
   - **Admission counts three bounds, in this order**, each refused with `UNAVAILABLE`, reason `TOO_MANY_SUBSCRIPTIONS`, metadata `limit` set to the bound's number, and metadata `bound` naming it (`connection`, `token`, `replica`):
     1. **The connection's share**, `subscriptions.per_connection` (default 1,000);
     2. **The token's share**, `subscriptions.per_token` (default 1,024, a quarter of the replica's);
     3. **The replica's limit**, `subscriptions.limit` (default 4,096), across every caller and repository that replica serves.

     The listener allows 1,100 concurrent HTTP/2 streams per connection (decision 13, tonic's `max_concurrent_streams`). So a connection's 1,001st subscription is refused before any stream waits for capacity, and 100 streams remain for its unary calls and fetches.
     - **The suite.** It opens its subscriptions with one token over one connection, and is refused at 1,001 with `limit` 1,000. That is at least the number it opened, and within its 1,024 tries. **The default configuration passes the suite**, so the image runs it with defaults.
     - **Following many repositories.** A client refused with `bound` `connection` opens another connection and subscribes there. One refused with `token` or `replica` backs off as 0127 decision 12 says, because another connection would only churn (R4.03's client; decision 18).
     - **The amendment.** This amends `docs/store-protocol.md:126` and `:179` ("the store's limit", "Open subscriptions per store"), and 0127 decision 15, from one store-wide limit to these three. An exact count across replicas needs a shared counter, written on every subscribe and close and left wrong by a crash. What the replica limit protects (a process's memory, tasks and file descriptors) is per process. The shares keep one token or one connection from holding all of it (S-450).
     - The per-token stream cap and the per-repository stream cap (decision 13) count fetch streams only. The suite opens every subscription on one repository with one token, and a cap of 16 per token or 64 per repository would refuse it with another code.
   - **Revocation.** On a `tokens` notice and on each 30 s reload, every open stream of a token now revoked or expired ends with `PERMISSION_DENIED`, `STORE_TOKEN_INVALID`, with the token's `state`. Streams register in a per-replica `StreamRegistry` by token id. That is 0049 decision 5's rule, within a second of the notice and within 30 s at worst. *(One case takes about 53 s: see the amendment of 2026-12-30.)*
   - **Keepalive** is an empty frame when 15 s of the store's `Clock` pass with no frame sent. The reader waits on the clock's change channel as well as a timer, so `ManualClock::advance` fires it, and only a frame sent to this reader resets it.
   - **Epoch.** An `epoch` notice restarts every wanted topic (`Broker::start` drops the ring, whose sequences the new epoch reuses), and wakes every reader, which ends with `STORE_RESTORED`.

10. **Collection: a bounded mark outside the fence, deletion in short fenced batches behind a barrier, bytes after the window plus the skew margin.** Each replica runs a scheduler. Every `gc.interval` (1 h) it claims one repository whose `gc_state.next_run_at` has passed (`FOR UPDATE SKIP LOCKED`, with a lease of 10 minutes) and collects it. A replica collects one repository at a time, and only while it is owner-valid (decision 8).
    - **Exact usage and the quota.** `repo_usage`'s counters are kept in the write path, in the transactions that change them:
      - inserting an object adds its bytes, its count, and its edge bytes (32 per edge);
      - anchoring subtracts them;
      - collecting subtracts them;
      - parts add to `partial_bytes`, and completing or collecting a partial subtracts them.

      `PutObjects` (decision 7, step (b)) refuses while a repository's sums are at or over any of `quota.unanchored_bytes` (16 GiB), `quota.unanchored_objects` (4,000,000), `quota.unanchored_edge_bytes` (256 MiB) or `quota.partial_bytes` (1 GiB), or the repository's own overrides (`quota set`). The refusal is `RESOURCE_EXHAUSTED` with an empty reason, metadata `limit` naming the quota, and `retry_after_ms` 1000. *(Changed for pending segments and `partial_bytes`: see the amendment of 2026-12-31.)*
      - **A push larger than the quota lands in steps, through a staging bookmark.** The quota counts only *unanchored* objects, and a ref's `UpdateRefs` anchors everything its target reaches. So a client whose push is refused with an `unanchored_*` `limit` anchors what it has uploaded:
        1. It creates or fast-forwards its staging bookmark `reef/push/<push-id>` (16 hex, random per push) to the newest commit whose whole closure it has uploaded (the push uploads parents and trees first), then resumes.
        2. At the end, it compare-and-sets the real bookmark once, to the tip, and deletes the staging bookmark; its closure stays anchored.
        - Bookmark names allow the prefix: any non-empty string of at most 255 bytes with no control character (`memory.rs:160-165`). The store gives `reef/push/` no special meaning. R4.03's import and R4.11's landing ignore bookmarks under it, and `docs/store-protocol.md` reserves it.
        - So the real bookmark moves once, intermediate states are never anyone's tip, an abandoned push leaves only a staging bookmark (deleted by the client's next push, or listed by `reef-store blocks --staging`), and R4.03's "one store operation" for the real ref holds.
        - A protected bookmark (R4.11) is only ever moved by landing, which a push does not do.
        - Waiting would not help: an upload is retained for at least 24 hours, so collection frees nothing in the meantime.
        - **Abandoned staging bookmarks expire.** `staging_pushes(repo_id, bookmark, objects, bytes, edge_bytes, last_step_at, expired_at)` records what each staging bookmark's steps anchored, and its tip. **Only expired rows count against the quota.** An active push's staged closure is anchored, like a throwaway ref's, which S-436 accepts until R4.08, so staging frees quota and the push can go on. Counting active rows would leave a push larger than the quota stuck after its first step.
          - When the client deletes its staging bookmark after moving the real one, the row is deleted.
          - A row is also deleted, expired or not, when an `UpdateRefs` moves a bookmark outside `reef/push/` and its anchoring walk meets the row's `tip`, either as its target or as an already-anchored edge. A real ref then reaches the staged closure. So a push that resumes after its staging bookmark expired, and completes, stops counting with no command.
          - `reef-store staging forget <repo> <push-id>` deletes a row by hand. It is for the rare case where the real bookmark reached the tip through a commit another ref had already anchored.
          - The owner's collector deletes a `reef/push/*` bookmark whose last step is older than `gc.staging_expiry` (7 days). A client that resumes later finds its staging bookmark gone (`REF_MOVED`), recreates it at its newest complete commit, and continues (R4.03 PR 10). It does so with an ordinary `UpdateRefs`-shaped deletion recorded as a `REFS` operation by caller `store`, and marks the row `expired_at`.
          - R4.02 never un-anchors, so an expired, uncompleted push's totals keep counting against the quota until R4.08's un-anchoring reclaims what only it reached, under decision 18's rule. They are visible as `reef_store_staged_abandoned_objects`, and the remedy before R4.08 is `quota set`.
        - **A single commit whose new closure exceeds a quota** cannot be anchored in parts, because `UpdateRefs` needs a complete commit. The refusal is explicit, with a remedy: the client finds that the refused upload belongs to a commit with no complete descendant to stage, stops, and reports the commit, its closure's size and the quota's name. The operator raises that repository's quota with `reef-store quota set`. The default of 4,000,000 objects fits a snapshot of about 3.5 million files, and the mark's memory bound below is computed from it. `quota set` refuses an override whose implied mark (100 bytes per object plus the edge bytes) exceeds `gc.mark_memory_limit` (1 GiB), so no override lifts the collector's memory bound.
        - A change ref (R4.07) cannot be staged through commits of other change ids. A proposal whose new ancestry exceeds the quota is pushed after that ancestry lands under a bookmark.
        - R4.03 PR 10 implements this in the client (decision 18). `MemoryStore`'s `unreferenced_object_quota` tests it.
      - The check reads before the call's own insert, so a repository can overshoot by what its concurrent calls carry: at most 32 calls per replica, each up to 3 MiB, plus their parts.
      - The quota adds no reason, since 0127 decision 12's retry rule covers the code. Per-repository roles are R4.09's.
    - **The mark**, one `REPEATABLE READ, READ ONLY` transaction with no fence:
      1. Read `t0`, the collector's clock.
      2. Stream every unanchored object's `object_id`, `edges`, `size`, `segment_id` and `retained_until` with a cursor, in id order, 10,000 rows a fetch.
      3. The roots are those with `retained_until > t0`. The mark walks their edges through unanchored objects only.
      4. The doomed set `D` is the unanchored objects with `retained_until <= t0` that the mark did not reach. It is put in topological order, parents before children (Kahn's algorithm over `D`'s own edges).

      Its memory is bounded by the quota: at most the unanchored edge bytes (256 MiB) plus about 100 bytes per unanchored object (4,000,000), about 650 MiB at the defaults, and never more than `gc.mark_memory_limit` (1 GiB).
      - A mark whose repository's counters would exceed that limit does not start. That can only happen if the limit was lowered after an override. The run is counted in `reef_store_gc_mark_refused_total` and logged at `error`.
      - **Replica sizing.** A replica needs serving memory (the broker's 64 MiB, the pool, and up to 16 assemblies of 16 MiB) plus one mark. `docs/store-server.md` sizes a replica at 2 GiB. The reference compose sets `mem_limit: 2g`, and a Kubernetes limit must leave room for `gc.mark_memory_limit` above serving. Past `gc.mark_timeout` (5 min), the run ends and is retried at the next interval. With exact counters, an aborted run leaves the quota correct. *(2 assemblies and 2 walks: see the amendments of 2026-12-31 for what they hold.)*
    - **The deletion**, in batches of at most 1,000 objects, in that order. Each batch is one transaction:
      1. `SET LOCAL lock_timeout = '100ms'`, then `pg_advisory_xact_lock(repo_id)`. On a timeout, the batch is retried after 1 s, at most 30 times, and then the run yields.
      2. Read the repository's `gc_resurrected` rows: in the first batch, every row; in each later batch, the rows whose id is above the highest id that existed when the previous batch held the fence. Each named object in `D` is removed from `D`, with every member of `D` it reaches (the edges are in memory). The run goes on with the rest, so a writer that keeps touching objects never stops collection.
      3. `DELETE FROM objects WHERE repo_id = $1 AND object_id = ANY($2) AND NOT anchored AND retained_until <= $t0 RETURNING segment_id, size, edges`, ids sorted.
      4. Decrement the segments' `live` and `live_bytes`; a segment whose `live` reaches 0 becomes `dead` with `dead_at` set to the collector's clock at this batch. Decrement the usage counters.
      5. Commit.

      A last batch deletes `partial_uploads` with `retained_until <= $t0` (their parts cascade), subtracts their bytes, and deletes exactly the `gc_resurrected` ids it read. So a writer of the repository waits for the collector at most 100 ms (the fence timeout, while the exclusive request queues) plus one batch. R4.19 measures that as `reef_store_gc_fence_hold_seconds`.
    - **The barrier.** A writer *resurrects* an object when it extends, or inserts an object with an edge to, an unanchored object whose `retained_until` is at or before the writer's clock plus `gc.skew_margin` (5 min). It inserts, in the same transaction, a `gc_resurrected` row naming the touched object: the expired one, not the new parent.
      - **Why no resurrection is missed.** A `gc_resurrected.id` is assigned when its row is inserted, not when its transaction commits, so ids can commit out of order (verified on PostgreSQL 14). The mark takes no fence, so no high-water mark is taken there. But every resurrecting transaction holds the shared fence, and each batch holds the exclusive one, so no resurrecting transaction is open while a batch runs. Every id that existed when a batch held the fence therefore belongs to a transaction that had already committed, or aborted, by then. So:
        - the first batch, reading every row, sees every resurrection committed before it, including one whose id is older than the mark's snapshot;
        - each later batch, reading ids above the previous batch's high-water mark, sees every resurrection committed since.

        A resurrection committed before the mark's snapshot is also in the snapshot itself: its object was extended, so it is a root, or its new parent is a root. Sparing it again is harmless. The high-water mark lives only within one run, so a sequence that restarts (after a logical-replication cutover, say) cannot mislead the next run.
      - `CheckObjects`, `PutObjects` and `UpdateRefs` phase 2 compute this from the row as it was, in the extending statement: a `WITH prev AS (… FOR UPDATE)` CTE returning `NOT prev.anchored AND prev.retained_until <= $now + $margin`.
      - The margin covers replica clocks up to 5 minutes apart. It decides only what the collector spares, never what it deletes, so the retention case's `deadline + 60 s` still collects. *(And the time from a transaction's reading of the clock to its commit: see the amendment of 2026-12-31.)*
    - **Why it never deletes what it must keep.** Every object the collector deletes is unanchored, was expired at `t0`, and, at the moment of its deletion, is unreachable from every object that is retained, anchored, or was resurrected:
      - In the mark's snapshot, nothing retained or anchored reaches a member of `D`. Retained objects are roots, and an anchored object's closure is anchored. Any object on a path to a member of `D` is in `D` too, or was reached by the mark, or is anchored.
      - After the snapshot, a member of `D` can become reachable in only three ways:
        - a new object names it, or names a member of `D` above it;
        - a writer extends it, or a member of `D` above it;
        - a ref's anchoring reaches it.

        The first two write `gc_resurrected` rows, which the next batch reads before deleting, and it removes the named object and its descendants from `D`. The third makes it `anchored`, which the `DELETE` excludes, and anchoring takes its whole closure.
      - `D` is deleted parents first. So a surviving object never names a deleted one, except an object inserted after that deletion, which is then stored incomplete. A `complete` flag therefore never goes stale, which is decision 6's monotonicity.
      - A `CheckObjects` that extends a member of `D` between batches reads `COMPLETE` with its closure intact. The next batch spares it and everything below it.
    - **Bytes**, in a later pass outside the fence, run only while owner-valid. Batches are at most 100 keys, each preceded by an owner-valid check with 10 s to spare on the suspend-counting clock, and abandoned after 5 s (decision 8):
      1. Select the candidates: `SELECT segment_id FROM segments s WHERE s.repo_id = $1 AND s.state = 2 AND s.dead_at <= $now - window - skew_margin AND NOT EXISTS (SELECT 1 FROM objects o WHERE o.repo_id = s.repo_id AND o.segment_id = s.segment_id)`.
      2. For each candidate, run DeleteObject (idempotent), then delete its row with the same conditions.
      - A dead segment never gains a row again, because new objects always go to new segments. So the key may go before the row. A crash between the two leaves a dead row whose key is already gone, and the next pass finishes it.
      - The `NOT EXISTS` skips any segment a row still names, so one drifted segment does not stop the pass.
    - **The backup window.**
      - Bytes are deleted no earlier than `dead_at + window + skew_margin`, and `dead_at` is the clock at the batch that killed the segment. So a Postgres point-in-time restore to any moment within the window finds every segment its rows name: a segment live at the restore point died after it, and its bytes outlive its death by the window.
      - With rule 4 of decision 8, a restore of both layers finds them too. That is the exit criterion's "no dangling blob reference".
      - No blob younger than the window is deleted, since `dead_at` is after `created_at`. `retained_until` is `now + max(24 h, window)`, 0127 decision 7's floor.
      - `retention set` applies an increase at once. A reduction applies only after the old window has passed (`retention_pending_secs`, `retention_pending_at`), so backups taken under the old value keep their promise.
    - **The orphan sweep**, per repository every `gc.orphan_interval` (1 h), run only while owner-valid. It needs no bucket listing: for each `pending` segment older than one hour, it runs DeleteObject (a missing key is fine), then deletes the row.
      - A call commits within its deadline (30 s), far inside the hour.
      - A database restored from a backup sweeps only the pending rows it holds, never a key it has no row for, and only after it becomes the owner. A segment written after the restore point is moved to trash only by `sweep-unknown`.
    - **The ledger and trash tidy**, in the same pass, run only while owner-valid and in the same short batches. For `l/{repo}/`, it deletes every key older than the retention window plus `gc.skew_margin`, except the greatest key of each kind and epoch, and no other. For `trash/`, it deletes keys older than `gc.trash_retention` (30 days).
    - **A crash mid-run** leaves committed batches, each of which kept the invariant above. A lease that expires is claimed again, and every step is idempotent.
    - The `Control` hook `collect` runs the mark, the batches, the bytes pass, the sweep and the tidy for every repository at the store's clock.

11. **The store's signing key: generated at first start, sealed in Postgres, rotated by command.**
    - **Generation.** At first start (`serve` or `init`), a replica takes the lock `(0x52454546, 2)`. When `signing_keys` has no current row, it generates an ed25519 key with `reef_evidence::SigningKey::generate`, which returns the PKCS#8 PEM and the SPKI PEM (`crates/reef-evidence/src/keys.rs:236-245`; [0057](0057-operator-identities-and-session-keys.md) decision 2's generator, as 0127 decision 11 says). It seals the PEM with AES-256-GCM under the current KEK (`ring::aead`, a random 96-bit nonce, the key id as associated data) and inserts it. *(Replaced in part: see the amendment of 2026-12-30.)*
    - **KEKs.** `signing.kek_files` is a list of files (mode `0600`), each holding 32 random bytes. The first is current; the others open rows sealed under older KEKs, matched by `kek_id`.
      - The KEK is one secret shared by every replica: `init --create-kek` writes it once, and the operator distributes it.
      - `serve` never creates one.
    - **Custody**, which 0127 decision 17 leaves to R4.02. The key lives in the store's metadata, sealed, not on disk as 0057 decision 2 keeps a daemon's. design.md requires the store's key "backed up alongside the metadata" (`:234`), and R4.18 includes it in the metadata backup. Sealing keeps a database dump from being a signing key, because the operator keeps the KEKs apart.
    - **`GetStoreInfo`** reports the current key's SPKI and id.
    - **Rotation.** `key rotate` runs one transaction. It sets `retired_at` on the current key first, then inserts the new one, because `signing_keys_one_current` refuses two current rows. Then it sends `key`.
      - Replicas reload on the notice and on every poll, so a replica that missed the notice catches up within 5 s.
      - Retired rows stay, so receipts and witnesses made under them still name a public key the store holds.
    - **Rewrapping.** `key rewrap` reseals every row under the first KEK in the list. Because replicas accept every listed KEK, it is not a flag day: add the new KEK first, rewrap, then remove the old one.
    - **The key signs nothing in R4.02.** No RPC of the five makes a witness or a receipt. A witness the store added on receipt would take one of an attestation's 16 slots and break `witness_caps`.
      - `reef_store::keys::Signer` (`sign_witness`, `sign_receipt`) exists so R4.11 and R4.12 call it.
      - The key exists from the first start, so its id can be pinned (R4.09) before anything is signed.
    - **The TLS identity.** The generated TLS identity (decision 13) is sealed the same way. Losing every KEK therefore loses both private keys: the signing key, and the TLS key with every client's SPKI pin. No repository data is lost.

12. **Authentication: store-issued tokens in Postgres, behind `reef-api`'s seam.**
    - **Issuing.** `reef-store token create --scope read|write|admin --label <text> [--expires <duration>]` prints `reef_<16 hex>_<secret>` once and stores `blake3(secret)`, [0049](0049-remote-listener.md) decision 5's form.
    - **`TokenAuthenticator`** implements the synchronous `Authenticator` over an in-memory snapshot of `tokens`: an `Arc<HashMap>` swapped under an `RwLock`, reloaded on a `tokens` notice and every 30 s.
      - It parses the id and always computes the digest of the presented secret.
      - It compares `blake3::Hash` values, whose equality is constant-time, against the row's digest, or against a fixed dummy digest for an unknown id.
      - Only when the secret matches does it judge `Expired` or `Revoked`, as 0049 decision 5 does. Otherwise it answers `Unknown`.
      - A revocation takes effect on every replica with the notice, or within 30 s at worst, and ends the token's open streams (decision 9). *(How the 30 s is kept is replaced, and one case takes about 53 s: see the amendment of 2026-12-30.)*
    - **The authorizer** is `ScopeAuthorizer`. Handlers call `Authorizer::allow(&caller, Some(repo_id), access, method)` again once they have resolved the repository. That is a no-op under `ScopeAuthorizer`, so R4.09's per-repository roles replace one `Arc<dyn Authorizer>` without touching a handler. *(Replaced in part: see the amendment of 2026-12-30.)*
    - **The seam.** `Server::start` takes both traits. R4.09 supplies its own, and adds its tables in its migrations. `Caller.identity_id` is `None`, and `owner_identity_id` is empty, until then.

13. **The listener: one TLS port, bounded per connection, per token and per repository.**
    - **TLS** as 0127 decision 3 and [0049](0049-remote-listener.md): rustls on ring, TLS 1.3 and 1.2, ALPN `h2` and `http/1.1`, no client authentication, `max_early_data_size = 0`, and no plaintext mode.
      - The certificate is either `tls.cert_file` and `tls.key_file` (PEM, re-read when their modification time changes, checked every 60 s), or neither.
      - With neither, the store generates an ECDSA P-256 identity with SAN `localhost`, `127.0.0.1` and `tls.generated_names`. It is kept sealed in `tls_identity`, so every replica serves one SPKI pin across restarts.
      - The certificate is re-issued over the same key with 30 of its 397 days left (the daemon's lifetimes, `remote/tls.rs:6-17`).
      - The server does not link `reef-daemon`'s `tls.rs`; it has its own module of the same shape.
    - **Connections.**
      - A connection from an address in `listen.trusted_proxies` must begin with a PROXY protocol v2 header within 5 s, or it is closed. The header's source address is then the client's address for every rule below. The parser is Reef's own, about 100 lines.
      - `trusted_proxies` must list the load balancers' exact addresses, never a whole subnet or pod network, because any host on the list can claim any client address. PROXY protocol v1 (HAProxy's default, AWS Classic ELB) is refused, which closes every connection from such a balancer. `docs/store-server.md` says both.
      - At most 4,096 connections per replica, and 256 per address (an IPv4 address or an IPv6 /64), counted before TLS.
      - At most 256 handshakes at once, each with a 10 s timeout.
      - A connection that makes no authenticated request within 30 s of its handshake is closed (0049 decision 11).
      - An address with 10 `STORE_TOKEN_INVALID` answers within a minute, and no request with a live token within the last 10 minutes, is in backoff: 60 s, doubling to an hour. Its new connections are closed before TLS, and on its open connections whatever is not a live token is refused. *(Replaced: see the amendment of 2026-12-30, PR 2c-2.)*
      - Because an address that showed a live token never enters backoff, an unauthenticated client behind a shared NAT or load balancer cannot lock out the clients beside it. Deployments behind an L4 load balancer configure PROXY protocol, or the per-address caps apply to the balancer.
      - HTTP/2: `max_concurrent_streams(1100)` (decision 9), with keepalive interval 30 s and timeout 20 s, as the daemon's remote router (`server.rs:239-241`).
      - `accept_http1` and `GrpcWebLayer` are R4.13's.
    - **Layers**, outermost first:
      1. `PeerGuardLayer`, the refusal counter;
      2. `AuthLayer`;
      3. `LimitsLayer`;
      4. `MetricsLayer`;
      5. `NotImplementedLayer`, under which a bare `UNIMPLEMENTED` on a declared `reef.api.v1` path gains `NOT_IMPLEMENTED`;
      6. then the five services.

      `ObjectService` accepts and sends `zstd`. The 4 MiB decode limit is tonic's default, unchanged.
    - **Per-call bounds.** Every protocol bound is the core's validation, before any SQL or bucket request.
      - Per token: 32 unary calls and 16 fetch streams (`FetchObjects`, `FetchCommits`) in flight. Subscriptions are bounded by decision 9's three shares instead.
      - Per repository and replica: 32 concurrent write calls and 64 fetch streams.
      - Per replica: a pool of 32 Postgres connections with a 2 s acquire timeout, 64 bucket requests, and 16 large-object assemblies. *(2 assemblies: see the amendment of 2026-12-31.)*
      - Every refusal is `RESOURCE_EXHAUSTED`, with an empty reason, `limit` naming the bound, and `retry_after_ms`, which clients honour (0127 decision 12).
      - Unary calls have a 30 s deadline. A fetch stream whose reader takes no frame for 60 s ends `UNAVAILABLE`.
    - **Isolation**:
      - every repository-scoped query names its `repo_id`;
      - one repository's writers serialize only on its own log lock and fence, and no lock is held across the bucket (decision 3);
      - a repository's bytes and ledger have their own prefix;
      - collection, quotas and limits are per repository.

      Toward R4.19 (1,000 agents, 10,000 operations a minute, p99 under 200 ms): steady-state unary calls are one or two short transactions. `UpdateRefs` on complete commits adds one ledger PUT after its commit. The log lock is held for the length of the `UPDATE`s, and fan-out is one feed read per write per replica.

14. **Operations: health, readiness, metrics, logs, audit, shutdown.**
    - **The ops listener** is a second socket, `ops.address` (default `127.0.0.1:9464`). It serves HTTP/1.1 over `hyper`, outside `AuthLayer` and outside the gRPC router, as the fail-closed rule requires (`auth.rs:15-20`).
      - It serves `GET /healthz` (200 while the process runs), `GET /readyz` and `GET /metrics`, nothing else, and no repository data.
      - With `ops.tls = false`, the address must be a loopback address; any other is a configuration error (exit 2).
      - With `ops.tls = true`, it serves TLS with the API listener's identity, on any address. In Kubernetes, the kubelet's probes use `scheme: HTTPS` (the kubelet does not verify the certificate), and Prometheus scrapes with `scheme: https` and the store's certificate as its `ca_file`.
      - `reef-store health` reads the same configuration and GETs `/readyz` on the loopback form of the address. Over TLS it does not verify the certificate, because it probes the local process.
    - **Readiness** is 200 when all of these hold:
      - every migration this build lists is applied (a newer database still serves a running replica, decision 3);
      - a `SELECT 1` succeeded in the last 2 s;
      - a bucket HEAD of `meta/owner` succeeded in the last 10 s (`init` creates it, so it exists on a fresh store);
      - the signing key is loaded;
      - the feed's connection is up;
      - the replica is not shutting down.

      Otherwise it is 503, with a JSON body naming each check. The body also carries `owner_valid` and the number of blocked repositories, which do not affect readiness: a non-owner still serves reads.
    - **Metrics** (`prometheus-client`, OpenMetrics text). No label names a repository, a token or a ref, which keeps cardinality fixed and nothing private on the port:
      - `reef_store_build_info{version,store_revision,api_revision}`;
      - `reef_store_rpc_requests_total{method,code}`, `reef_store_rpc_duration_seconds{method}` (a histogram from 1 ms to 10 s: R4.19's p99) and `reef_store_rpc_in_flight{method}`;
      - `reef_store_stream_frames_total{method}` and `reef_store_stream_bytes_total{method}`;
      - `reef_store_subscriptions`, `reef_store_subscription_refusals_total{bound}`, and `reef_store_subscription_delivery_seconds`, from an operation's `recorded_at` to its frame's send: R4.19's delivery latency through the broker;
      - `reef_store_broker_{items,bytes,hits_total,misses_total,evicted_total}`, from `Broker::stats` (`lib.rs:577`), and `reef_store_feed_reconnects_total`;
      - `reef_store_repo_lock_wait_seconds`, a histogram of the wait for the log lock: R4.19's landing-queue signal;
      - `reef_store_objects_stored_total{kind}` and `reef_store_object_bytes_stored_total`;
      - `reef_store_anchored_objects_total` and `reef_store_anchor_batches_total`;
      - `reef_store_ledger_seconds` (histogram), `reef_store_ledger_failures_total`, `reef_store_ledger_conflicts_total`, `reef_store_blocked_repositories`, `reef_store_owner_valid`, `reef_store_owner_generation`, `reef_store_conditional_retries_own_total`, `reef_store_bucket_unnamed_keys` and `reef_store_epoch`;
      - `reef_store_db_pool_connections{state}`, `reef_store_db_transaction_seconds{name}` and `reef_store_db_errors_total{kind}`;
      - `reef_store_bucket_requests_total{op,outcome}`, `reef_store_bucket_seconds{op}` and `reef_store_bucket_corrupt_total`;
      - `reef_store_gc_runs_total{outcome}`, `reef_store_gc_mark_seconds`, `reef_store_gc_fence_hold_seconds`, `reef_store_gc_resurrections_total`, `reef_store_gc_objects_deleted_total`, `reef_store_gc_segments_deleted_total` and `reef_store_gc_last_success_timestamp_seconds`;
      - `reef_store_auth_refusals_total{state}`, `reef_store_connections`, `reef_store_tls_handshake_failures_total`, `reef_store_backoff_addresses` and `reef_store_resource_refusals_total{limit}`.
    - **Logs** are ADR 0009's.
      - `tracing` by full path, with output to stderr only: a container's log is its stderr, and there is no file.
      - The filter is `REEF_LOG` and the format `REEF_LOG_FORMAT`, through `reef_client::logging::stderr_layer` (JSON with RFC 3339 UTC timestamps when not a terminal).
      - `#[tracing::instrument(skip_all, fields(..))]` on every handler, and `log_failure!`'s rule: caller errors at `warn`, others at `error`.
      - Field names come from `reef_store::telemetry::fields` (`repository_id`, `token_id`, `method`, `sequence`, `segment_id`, `object_id`, `epoch`, `error`), or end in `_count`, `_ms` or `_bytes`. A test, `field_names_are_standard`, scans `crates/reef-store/src`, as `reef-lib`'s scans its own.
    - **Audit** (the threat model's fifth requirement, `threat-model.md:536-544`). Every mutation logs one `info` event to target `reef_store::audit` with the token id:
      - `CreateRepository`;
      - `UpdateRefs`, with its sequence;
      - `PutObjects`, with counts and bytes;
      - `PutAttestations`, with ids;
      - every ledger conflict and block, epoch raise, and ownership change, with its cause;
      - every CLI write (`token`, `key`, `retention`, `restore-finish`).
    - **Shutdown.** On SIGTERM or SIGINT:
      1. Readiness turns 503 at once.
      2. After `shutdown.drain` (5 s, for a load balancer to stop routing), the listener stops accepting. Live subscriptions end with `UNAVAILABLE` and `retry_after_ms` 1000, so readers resubscribe elsewhere with their cursor.
      3. Unary calls in flight get `shutdown.grace` (20 s) and are then aborted, which rolls back their transactions.
      4. The collector stops at its next batch, and the pool closes.

      Exit codes follow the daemon's `exit_code` (`run.rs:143-161`): 2 for a bad configuration file, a flag, a KEK problem, a bucket without conditional writes, or an ownership record naming another store; 1 otherwise, including a database newer than this build.

15. **Configuration.** `config.toml` is read from `--config` or `REEF_STORE_CONFIG`, and parsed with `toml`, `humantime-serde` and the daemon's size form. Every section has `#[serde(deny_unknown_fields, default)]`, and a `KEYS` table is checked by a test ([0013](0013-daemon-state-directory-and-configuration.md)'s conventions). The sections:
    - `[listen]`: `address` (default `0.0.0.0:7470`), `trusted_proxies`, and the connection limits;
    - `[tls]`;
    - `[ops]`: `address`, `tls`;
    - `[database]`: `url` with no password, `password_file`, `tls = "require" | "disable"`, `plaintext_ok`, `ca_file`, `max_connections`, `migrate_on_start`;
    - `[bucket]`: `endpoint`, `region`, `name`, `prefix`, `path_style`, `access_key_id_file`, `secret_access_key_file`, `plaintext_ok`, `ca_file`;
    - `[signing]`: `kek_files`;
    - `[subscriptions]`: `limit`, `per_token`, `per_connection`, `poll_interval`;
    - `[gc]`: `interval`, `orphan_interval`, `mark_timeout`, `mark_memory_limit`, `skew_margin`, `trash_retention`, `staging_expiry`;
    - `[ownership]`: `instance`, the name this database is known by in the fence record (default: the database URL's `host:port/dbname`), and `system_identifier`, set only where the provider revokes `pg_control_system()`;
    - `[quota]`: `unanchored_bytes`, `unanchored_objects`, `unanchored_edge_bytes`, `partial_bytes`;
    - `[limits]` and `[shutdown]`;
    - `[attestations]`: `sigstore_trusted_root_file`, which defaults to the embedded root, as `MemoryStore` does.

    Secrets are read only from files, never from the configuration file itself or from environment variables. So the file can be shown, and a container's secrets are mounted files.

    `database.tls = "disable"` and an `http://` bucket endpoint are accepted for a loopback host (or a Unix socket, for the database). They are also accepted for another host when that section sets `plaintext_ok = true`, which the store logs at `warn` at start. The reference deployment sets it on its private network. `ops.tls = false` is never accepted off loopback. The retention window is not in the file (decision 4).

16. **The Docker image and its release.**
    - **The image.** `packaging/store/Dockerfile` copies the `dist`-profile musl static binary onto `gcr.io/distroless/static-debian12:nonroot`, pinned by digest. It has CA roots for the bucket, user 65532, no shell, and a read-only root filesystem. `ENV REEF_STORE_CONFIG=/etc/reef-store/config.toml`, so `HEALTHCHECK CMD ["/usr/local/bin/reef-store", "health"]` finds the configuration. `EXPOSE 7470`, `ENTRYPOINT ["/usr/local/bin/reef-store"]`, and `CMD ["serve"]`. The image's default configuration keeps the ops listener on loopback.
    - **The release** (`release.yml`):
      - The `build` step adds `-p reef-store` only when `$TARGET` is a musl target, inside its one `cargo build` command (`:264-270`), whose matrix is `:239-242`.
      - A new `scripts/package-store.sh <bin-dir> <version> <target> <out-dir>` packs `reef-store-<version>-<target>.tar.gz` (the binary, `LICENSE`, `README.md`). `scripts/package.sh`, which packs `reef` and `reef-daemon`, is unchanged.
      - The `checksums` job's counts become 6 tarballs (`:424`) and 18 lines of `SHA256SUMS` (`:440`).
      - A new `store-image` job needs `build` and has `permissions: packages: write`. The workflow default stays `contents: read` (`:83-84`). It runs `docker buildx` for `linux/amd64` and `linux/arm64` from the two musl archives, with `SOURCE_DATE_EPOCH` set to the tag's commit time and `rewrite-timestamp=true`, so a rebuild of a tag gives the same layers. On a tag it pushes `ghcr.io/reef-vcs/reef-store:<version>`.
    - **The reference deployment** is `packaging/store/compose.yaml`: Postgres 17, MinIO pinned by digest, and the store, with its secrets as files and `plaintext_ok` on its private network. R4.18 configures it with point-in-time recovery and bucket versioning.

17. **Conformance in CI, and what the Mac does.**
    - **In process, gated by PR.** `crates/reef-store/tests/conformance.rs` starts `tests/support`'s `TestStore`. It has:
      - a fresh database `reef_store_t_<random>`, owned by a non-superuser role and created from `REEF_STORE_TEST_DATABASE_URL`;
      - a fresh `prefix` in the bucket at `REEF_STORE_TEST_S3_ENDPOINT`;
      - a `ManualClock`;
      - the default subscription limits, a pool of 8 connections, and the retention window at 24 h;
      - four tokens minted through `db::tokens`.

      It passes `Endpoint::new(url, pin).with_control(bridge)` to `conformance::run_only` with the cases the PR's RPCs serve. The brief lists them by name, ending with `conformance::run`, 13 passed and 0 skipped, in PR 6.

      The bridge (`tests/support/control.rs`) implements `Control` through `reef_store::testing::Hooks`:
      - `advance_clock` and `now_ms` act on the `ManualClock`;
      - `collect` runs decision 10;
      - `snapshot` copies every repository-scoped table into a schema `reef_snap_<n>`, in one REPEATABLE READ transaction;
      - `restore` truncates those tables, copies the snapshot back, and calls `restore-finish`'s raise on the owning database (decision 8). Store identity, ownership, tokens and the epoch are not repository state and are not rolled back;
      - `seed_operations` appends `TRANSITION` operations through `db::log::append`, the function `UpdateRefs` uses, and then the ledger;
      - `protect_bookmark` inserts a `protected_bookmarks` row;
      - `set_frame_bytes`, `cut_after` and `keepalive_now` set the `Knobs` the framers and readers read.

      `Control`'s methods are synchronous, so the bridge runs each with `tokio::task::block_in_place` and `Handle::block_on`, and the test runs on the multi-threaded runtime.
    - **The differential test.** `tests/differential.rs::matches_memory_store_over_500_calls` runs five seeded sequences of about 500 mixed calls each against `MemoryStore` and the server: creates, puts with parts, checks, ref updates that succeed and fail each way, attestations, lists, fetches, and subscriptions.
      - It does not collect and does not advance the clock, because the two collectors keep different sets by design: `MemoryStore` marks from refs, and this one keeps anchored objects.
      - These must be equal: codes, reasons, metadata keys, object states, sequences, ref targets, page contents, and each stream's concatenated operations or objects with its final cursor.
      - Repository ids, op ids (recomputed per side with the core's `op_chain`, over each side's own repository id) and timestamps are normalized.
    - **Out of process, the shipped binary.** The `store` job builds the image and runs it with its **default** configuration against the same services. It uses `--network host`, so the store reaches the services' loopback ports. `conformance::run` with no `Control` must report exactly 9 passed, with `every_reason_is_reachable`, `streams_resume`, `subscriptions` and `retained_until_is_a_day_ahead` skipped. That proves the release build, as operators run it, serves the protocol, including the hook-free subscription refusal.
    - **The `store` job** (ubuntu-24.04) is required by `ci-ok`. Its `needs` gains `store`, and its script gains `STORE: ${{ needs.store.result }}` and `"$STORE" == "success"` (`ci.yml:833`, `:841-860`).
      - `scripts/store-services.sh up` runs Postgres 17 and MinIO with `docker run`, images pinned by digest. A `services:` container takes no command, and MinIO needs `server /data`.
      - Each service listens on `127.0.0.1` on a free port the script picks and passes to `-p`, so the port survives the container's restarts and the job does not depend on 5432.
      - The script waits until each service answers, creates the bucket with `curl --aws-sigv4`, and writes the URLs and credentials to `target/store-services.env`.
      - Then `cargo nextest run -p reef-store-core -p reef-store-testing -p reef-store` runs with `REEF_STORE_TESTS_REQUIRE_SERVICES=1`, so a test that finds no service fails instead of skipping (the executor's `REEF_EXECUTOR_TESTS_REQUIRE_SANDBOX` precedent, `ci.yml:241`).
      - The `continuity` tests, which restart, kill and back up the Postgres container, run only when `REEF_STORE_TEST_CONTINUITY=1`, in their own step, alone. Without that variable they skip, even with `REEF_STORE_TESTS_REQUIRE_SERVICES=1`.
      - The image run follows.
      - **The S3 server is pinned by digest, and its semantics are tested.** `tests/repository.rs::conditional_writes_against_the_service` checks, against the real server:
        - `If-None-Match: *` (200, then 412);
        - `If-Match` with a stale ETag (412), and with the current one (200);
        - a conditional PUT that lands but whose response a `FaultBucket` over `S3Bucket` drops, so the retry gets 412 and the GET finds its own `write_id`.

        Swapping the server is then one run of this test.
      - **The large push.** The required job runs `gc::a_push_larger_than_the_quota_lands_in_steps` with the repository's quotas set to 10,000 objects and a 60,000-object history, which exercises the same steps in seconds. The default-quota run, 3,000,000 objects (`#[ignore]`), is in a separate `store-nightly` workflow (schedule and `workflow_dispatch`, a 120-minute budget), which `ci-ok` does not need. On failure it opens or updates one issue, "store-nightly failing" (`gh issue create`/`gh issue comment`, with `permissions: issues: write`), assigned to R4.19's owner, who triages it.
    - **The Mac, and `just test` elsewhere.** The service-backed tests print `skipped: no Postgres and S3 (REEF_STORE_TEST_DATABASE_URL unset)`, which a nextest override shows on success. Everything else runs there:
      - the core's unit and property tests;
      - `MemoryStore`'s 13 of 13;
      - the server's unit tests, which need no database, over `FsBucket` and `FaultBucket`: config, the migration digests, sealing and the KEK list, the token comparison, SigV4 against AWS's published test vectors, ledger key order, the PROXY parser, and the field-name scan.

      The Mac's sandbox blocks port 5432, and its jobs run no containers. The server's database behaviour is a Linux property, so its required check is the Linux job, as Watchman's is.

18. **What later tickets fill, and the seams R4.02 leaves.**
    - **R4.09**:
      - its own `Authenticator` and `Authorizer`, passed to `Server::start`;
      - the handlers' second `allow`, with the repository id;
      - identity columns and roles in its migrations (0030s);
      - whether a role changes decision 9's per-token share.

      Who may add a witness stays its open question from 0127.
    - **R4.11**: the store holds no jj repository in R4.02, and none persists per repository afterwards either, as the expected starting shape.
      - A landing writes its commit with jj-lib over `ReefBackend` in a scratch repository. That repository's `ObjectSource` reads this store's objects through `reef_store::store::ObjectReader` (verified reads by id), and the store's log, not a jj operation log, records the result (0127 decisions 10 and 17).
      - Linking jj-lib into the server is R4.11's `crate_graph` change, in a crate of its own.
      - R4.11 also writes `protected_bookmarks`, a `landing_requests`-like table in its migrations, and `LAND` and `TRANSITION` operations through `db::log::append` under the log lock, ledgered by the same `ensure`. It signs receipts with `Signer`.
    - **R4.12**: a follower task in the server process, a client of an upstream through `reef-sync`. It writes through the same internal `Store` methods the handlers call, and signs its forwarding witness with `Signer::sign_witness`.
    - **R4.13**: `accept_http1`, `GrpcWebLayer`, and the `reef.api.v1` services on this listener (`OperationService` reading `operations`, `PresenceService` from a hub).
    - **R4.18**:
      - the backup procedure, point-in-time recovery and versioning in `compose.yaml`;
      - the restore procedure ending in `restore-finish`;
      - decision 8's four rules, `--same-history` for planned moves, `sweep-unknown` and `bucket audit` in its runbook;
      - a rehearsal of a real point-in-time recovery in CI.
    - **R4.08**: removing anchors, under one rule. It may un-anchor only objects that no commit reaches which left every ref less than `window` ago.
      - From its first migration (0020s), it records each commit a ref stops naming and when (`recent_roots (repo_id, commit_id, left_at)`, written by `UpdateRefs` under the log lock). It un-anchors nothing until one window after it starts recording.
      - Its un-anchoring runs a full mark from refs and `recent_roots`, with decision 10's batch-and-barrier deletion.
      - The rule keeps a ref's last closure servable as rows, not only as bytes, for one window after the ref moves. A lagging follower, a federating store, or a database restored to a point within the window then still finds every object its refs reach.
      - Draft retention, and its opaque operation blobs, are R4.08's too.
    - **R4.03's client** (PR 10):
      - pushes in generation order, parents and trees first;
      - on `RESOURCE_EXHAUSTED` whose `limit` names an `unanchored_*` quota, stages through `reef/push/<push-id>`, moves the real bookmark once at the end, and stops with an explicit error for a single commit too large for the quota (decision 10);
      - ignores bookmarks under `reef/push/` when it imports;
      - compares epochs per store repository, never `GetStoreInfo`'s floor against a repository's (decision 8);
      - opens another connection when a subscription is refused with `bound` `connection`, and backs off for `token` or `replica` (decision 9).
    - **R4.07** pushes a proposal whose new ancestry exceeds the quota after that ancestry lands under a bookmark.
    - **R4.07**: `ArtifactBytes` over the `a/` prefix, with the same window rule.
    - **R4.19** measures, and decides from what it measures:
      - sharding by `repo_id`: every repository-scoped statement already names one, and the global tables move to a control database;
      - an object cache, per-object compression, and segment compaction (`live_bytes`);
      - the ledger's latency, the collector's fence hold, and the subscription limits.

## Consequences

- **One implementation of the protocol's rules.** A fix to an order of checks, a token format or a walk changes `MemoryStore` and the server together. The suite runs against both, and the differential test compares them call by call.
- **What a store needs**:
  - Postgres 16 or later;
  - an S3-compatible bucket with five operations and read-after-write listing, where a GET sent after a PUT was answered returns it or a later one;
  - one shared 32-byte KEK file.

  Losing every KEK loses the private signing key and the TLS key, and with it every client's pin, but no repository data. Running `key rotate` after a new `init` makes new keys, and the public keys stay.
- **Storage in Postgres.** Postgres holds every object's row and the edges of trees, commits and chunk lists (32 bytes an edge), about half the size of those encodings. Blobs, the bulk, are only in the bucket.
- **The ledger's cost.** Every write, and every read that first shows a position, pays one conditional bucket PUT after its commit. The ledger tidy deletes keys older than the window. A position seen by another replica first costs one GET. R4.19 reads the PUT's latency as `reef_store_ledger_seconds`.
- **A restore is safe without a person, and becomes writable with one.** A restored or copied database serves what was already shown, refuses writes as a non-owner, and blocks any repository whose position another history showed. `restore-finish --takeover <owner_id>` makes it the owner and raises the epoch, and daemons then see `STORE_RESTORED`. `--same-history` takes over without a raise when the bucket proves nothing shown was lost. One blocked repository costs only its own followers a `store-reset` (`repo-reset`). Nothing freezes the whole store.
- **First pushes.** A first push of a large history pays one row update per object it anchors, in batches outside the log lock. Steady-state pushes anchor only what they add.
- **Retention.** Objects a ref once reached stay until R4.08. Unreferenced uploads live `max(24 h, window)`, and then their bytes live another window plus the skew margin.
- **Collection.** A collection run delays a repository's writers by at most 100 ms plus one batch, per batch. Writers of other repositories never wait for it. Its memory is bounded by the quota.
- **Threat model.** It gains S-446 to S-453. S-436 moves to mitigated, and S-432 to S-435, S-437 and S-445 name R4.02's tests.
- **What we maintain**: a second migration list, a SigV4 signer with conditional PUTs, a PROXY protocol parser, the chained ledger, the ownership fence, and a release image.

## Alternatives considered

- **A second implementation of the protocol in the server, with no refactor of `reef-store-testing`.** Rejected: thousands of lines of rules would exist twice, and the suite checks only the cases it has.
- **`MemoryStore` made generic over a storage trait.** Rejected: an async trait over Postgres would leak into the in-memory server, and a trait with one call per object does not fit the server's batched rounds.
- **`sqlx`.** It has built-in migrations and checked queries. Rejected: compile-time checking needs a database, or committed query data, in every build, and its dependency graph is several times `tokio-postgres`'s. The daemon's migration list is already Reef's convention.
- **`aws-sdk-s3`, `object_store`, `rusty-s3` or `reqwest`.** Rejected: the first two bring hundreds of crates, or a TLS stack whose defaults select aws-lc. `reqwest`'s `rustls` feature enables aws-lc, which is checked (decision 1). `rusty-s3` and `reqwest` both bring `url` and its Unicode tables, for request signing that `ring` already does. Five operations need none of them.
- **One content-addressed bucket key per object, shared across repositories.** It is the simplest layout. Rejected: it costs a PUT per object (4,096 per call at worst), and a collected key that a concurrent upload of the same content re-creates races the collector's delete.
- **Partial parts in the bucket, or as S3 multipart.** Rejected: multipart parts are at least 5 MiB, and parts in the bucket need the same per-caller bookkeeping in Postgres, plus a cleanup.
- **Small objects or trees inline in Postgres.** Walks would need no bucket reads. Rejected: design.md puts object bytes in the bucket and metadata in Postgres, and the database and every backup would grow with every tree version.
- **An orphan sweep that lists the bucket and deletes keys no row names** (the first draft). Rejected: a database restored from a backup, or a scratch copy started against the production prefix, sees production's newer segments as orphans and deletes them. Pending rows let each database sweep only what it began.
- **A full mark from refs on every collection, with no anchoring.** Rejected: it reads every edge of a repository each run, and a busy repository's head moves faster than such a mark finishes.
- **The whole unanchored mark under the exclusive fence** (the first draft). Rejected: it stalls every writer of the repository for the length of the mark.
- **A high-water mark of `gc_resurrected.id` taken at the unfenced mark** (the third draft). Rejected: ids are assigned at insert and commit out of order, so a resurrection could be missed. Only fenced batches take a high-water mark.
- **A resurrection counter that aborts the run** (the second draft). Rejected: one writer touching expired objects could hold collection to one batch per interval. Rows name what was touched, and only that is spared.
- **Usage counters written by the collector** (the drafts). Rejected: they lag by an interval, never update when a run aborts, and let an oversized mark grow without end.
- **Anchoring the whole closure inside the `UpdateRefs` transaction** (the first draft). Rejected: a 1-million-object first push held the log lock for about 1,000 batch updates.
- **SERIALIZABLE transactions.** Rejected: hot repositories would retry on serialization failures, and the locks above make the order explicit and testable.
- **0049's per-token stream cap counting subscriptions** (all four drafts). Rejected: the suite opens every subscription with one token, and the cap refused the 17th with another code.
- **A replica limit with no shares** (the second draft). Rejected: one `read` token held every slot, and revocation did not release them.
- **An HTTP/2 stream cap below the subscription share** (the drafts). Rejected: a subscription past it waits instead of being refused, verified with the locked hyper and h2.
- **Store-wide subscription counting in Postgres** (advisory locks per slot). Rejected: it needs one held session per subscription, against Postgres's default of 100 connections, and cannot reach R4.19's 1,000 agents.
- **Per-stream `LISTEN`, or polling the log per subscriber.** Rejected: design.md rules out notifications per stream (`:241`), and per-subscriber polling multiplies reads by readers. The broker exists for this (0038).
- **Detecting a restore by the epoch marker alone** (the first draft). Rejected: a point-in-time restore of Postgres alone, with no `restore-finish`, left the marker equal to the database's epoch.
- **A bucket LIST before every write** (the second draft). Rejected: it cost a LIST per write, and it missed a write that straddled a failover.
- **The incarnation probe, a background full check, a store-wide freeze, `adopt`, and ownership by handoff and takeover timers** (the third draft). Rejected, after two rounds of fixes to that premise failed. Detecting "this database is behind" in advance needs a probe per repository per incarnation, a full scan, races between the check and an adoption, and heuristics to tell a restart from a copy. The guarantee clients need is narrower: no position is shown twice with different histories (G1). A conditional create of a chained ledger key checks exactly that, at the moment of showing, with no prior state. An ownership record advanced by `If-Match` gives the one-database rule (G2) with no timing heuristics but local durations.
- **The conditional ledger key created inside the log-locked transaction, before the commit.** It rolls a conflicting write back instead of blocking the repository. Rejected: it puts a bucket PUT inside every writer's lock, which caps a repository's writes at about one per PUT latency. Blocking after the commit gives G1 too, because nothing at or above the conflict is shown.
- **Ledger keys without content, checked by "is any key above my head"** (the second and third drafts). Rejected: that needs a LIST, and cannot tell a concurrent writer from another history without a fresh read. A chain in the key answers both with one conditional PUT.
- **Detecting a restore by Postgres's timeline, system identifier, or start time** (the third draft's incarnation). Rejected: none is needed once showing a position is itself the check.
- **Raising the epoch automatically on detection** (the second draft). Rejected: a scratch copy on the production prefix would raise production's epoch.
- **A static token list in `config.toml`.** Rejected: issuing or revoking a token would need a restart of every replica, and R4.09 and R4.10 extend a table, not a file.
- **The signing key in a file as a daemon's, or in plaintext in Postgres.** Rejected: every replica needs the key, R4.18 must back it up (design.md `:234`), and a database dump must not be a signing key.
- **Health over gRPC (`grpc.health.v1`) on the API port.** Rejected: a new crate, either declared in the access tables or exempted from `AuthLayer`, for what an HTTP probe does.
- **A plain-HTTP ops port on any address.** Rejected: it carries no repository data, but nothing plain should be reachable from another host. TLS off loopback costs one flag.
- **`bucket.conditional_writes = "emulate"`** (the fourth draft). Rejected: under a split brain both databases GET then PUT the fence, share one `owner_id`, and advance it in lockstep, and both create ledger keys last-writer-wins, so G1 and G2 fail silently.
- **Stepping the real bookmark through history** (the fourth draft). Rejected: every intermediate state was public, an abandoned push left the bookmark mid-history, and a rewrite was force-moved through the new line. A staging bookmark keeps all of that private.
- **One store-wide epoch** (0127 as written). Rejected for R4.02: clearing one repository's block forced every daemon of every repository through `store-reset`. Clients already keep epochs per repository.
- **A fence that compares only `owner_id` and `generation`** (the fourth draft). Rejected: a copy of a stopped owner carries both, and took the fence by itself. The record names the database's identity.
- **A larger quota allowance for a push in progress.** Rejected: a push's unanchored objects are exactly what the mark must hold in memory, so an allowance breaks the mark's bound; anchoring in steps keeps it.
- **Per-address backoff alone** (the second draft). Rejected: behind a shared address, one unauthenticated client locked out everyone.
- **Running the conformance suite only out of process.** Rejected: 4 of the 13 cases would be skipped forever, and a skip is not a pass.
- **A `Control` bridge inside `reef-store`'s `testing` feature.** Rejected: the feature would name the unpublished `reef-store-testing` and block publishing, which is the daemon's problem.

## Open questions

- **Segment compaction** (R4.19). One anchored object keeps its whole segment, up to 3 MiB, alive. `segments.live_bytes` gives the waste. R4.19 decides whether a compaction pass is needed before the first public store; such a pass rewrites live objects into new segments under the fence, in batches.
- **The ledger's cost at scale** (R4.19). Each write pays one PUT after its commit, and the ledger tidy deletes the key later. If `reef_store_ledger_seconds` dominates the 200 ms p99, R4.19 chooses between a bucket with lower-latency writes and coalescing ledger keys across repositories per replica.
- **Roles and the subscription shares** (R4.09). Whether a role changes a token's share of a replica's subscriptions.
- **Transaction-mode connection poolers** (R4.19). The feed and the continuity check need a session. A deployment behind such a pooler needs a direct connection for those two, which R4.19 decides if it measures a need for the pooler.
- **A real point-in-time recovery rehearsal** (R4.18). R4.02's tests restore a base backup and roll rows back by hand. R4.18 runs the full recovery procedure, including `restore-finish --takeover`, in CI.
- **Which S3-compatible servers are supported** (R4.18). The store refuses a bucket without conditional writes. `tests/repository.rs::conditional_writes_against_the_service` makes checking another server one test run; R4.18 runs it against the servers its documentation names.
- **MinIO's image** (R4.18). The reference deployment and CI pin MinIO by digest. If its community images are no longer maintained when R4.18 hardens the reference deployment, R4.18 picks another S3-compatible server. The store needs only the five operations and read-after-write listing.

## Amendment, 2026-12-27 (R4.02 PR 1): the quota refuses at n

Decision 1's `MemoryStoreBuilder::unreferenced_object_quota(n)` refuses `PutObjects` with `RESOURCE_EXHAUSTED`, `limit` `unanchored_objects`, while `n` or more stored objects are reached by no ref: the same at-or-over comparison as decision 10's `quota.unanchored_objects` and decision 7 step (b). Decision 1's own text above is unchanged; the two stores agree on the boundary.

## Amendment, 2026-12-29 (R4.03 PR 10b): one staging bookmark per line of history

Decision 10 has a push create or fast-forward one staging bookmark to the newest commit whose closure it has uploaded. A history with merges wedges it. The newest uploaded commit need not descend from the others, so another branch's commits stay unanchored and count against the quota, and once they fill it the push can upload nothing and has nothing newer to stage.

So a push keeps one `reef/push/<id>` bookmark for each line of history it has uploaded, each with its own random id. Every uploaded head that is not yet anchored fast-forwards the bookmark of a line it descends from, or starts one. The last `UpdateRefs` moves the real bookmark and deletes them all; a push with more lines than one call takes deletes the rest in further calls. `staging_pushes` and expiry are per bookmark, and do not change.

## Amendment, 2026-12-29 (R4.02 PR 2b): the fence, the write check, the ledger and the schema

Checks of decisions 3, 4 and 8 against a model, a database and a primary with its standby, made while this part was built, found that rules above do not hold as written. Each rule here replaces that text, which is left as it was but for pointers here, one sentence about the bucket and the reason a commit is never cancelled. `crates/reef-store` holds each rule of this part to a test.

**The lease (decision 8).** Every replica GETs `meta/owner` every 5 s. An answer that names its database (`store_id`, `owner_id` and identity) makes it owner-valid for 30 s from when the GET was sent, on its suspend-counting clock. Nothing read from Postgres makes a replica owner-valid or says for how long. A takeover's database writes nothing, to the bucket or to its own tables but for the takeover's fields, until 60 s after its PUT is known to be in place. Every lease of the old owner comes from a GET sent before that PUT landed, so it has ended by then, with 30 s for requests in flight.

**Acting on what Postgres says (decision 8).** A row is read in one statement with the oid and the system identifier of the database that answers. It covers a record if those are the record's, it has the record's `store_id` and `owner_id`, and a higher generation or the same generation and `write_id`. A replica compares them with those it read at its start, so one whose address comes to reach a copy, renamed into place or restored from a dump under the same name, writes nothing until it is restarted or reaches its own database again. A configured `ownership.system_identifier` cannot be checked so. A transaction whose row does not cover the record held when its first statement was sent is refused, and its connection and all idle ones are closed. Before anything read from Postgres is acted on in the bucket, a commit made after the read on the same server is acknowledged. A read-only transaction's commit waits for no standby, so the reader takes `FOR KEY SHARE` on the repository's `ledger_heads` row. Nothing may cancel that commit, since Postgres answers a cancelled wait with success.

**The heartbeat (decision 8).** The holder of lock 3 reads the record and the row, commits the next generation and a fresh `write_id` to the row, and PUTs them with `If-Match` once the commit is acknowledged. A row one ahead of the record is a PUT that has not landed: the same pair is committed and sent again. A row further ahead means that the record read is older than what this database has sent: another holder's beats came between, and the `ETag` then refuses the PUT, or an operator restored an older copy. The beat commits the generation after the row's and PUTs that. There is no fourth step. The heartbeat gives no validity. It finds a database that was rewound or left behind, and shows a takeover that the owner lives. When the record has not changed for 30 s, a replica closes its idle connections, and its lock session if it does not hold the lock.

**The takeover (decision 8, PR 4).** `restore-finish --takeover` watches the record for 60 s and starts again on any change of its `ETag`. It commits `takeover_owner_id`, PUTs the record under it, and waits 60 s from the answer that shows the PUT in place. Only then does it raise the epoch and commit `owner_id`, `owner_generation` and `owner_write_id`. `--force` skips the watch and never the wait. Run again after a stop, it knows its record by `takeover_owner_id` and waits the whole 60 s again.

**What remains.** Two databases that share one identity, such as an old primary left up under asynchronous replication, are both owner-valid, since the record names them both. A beat that one lands shuts out the other once the other's replicas hear of it, within 5 s: their rows no longer cover the record, and a request under way takes the record again for each window of positions it reads. Nothing says which of the two lands it. Where the old primary does, it stays the owner for as long as it runs, and every write made there is lost with it. There is no bound on that, so stop it.

A request can also be late. A process stopped between its check and its request sends late, as does a virtual machine whose clock misses a pause. The network can hold a request that was sent: a ledger PUT, with its 32-byte body, fits in a socket's send buffer, closing the connection does not recall it, and TCP goes on resending it until a partition heals or the system gives up. A late PUT of the record is refused by its `ETag`. A late ledger key under an epoch that is still current, as `restore-finish --same-history` keeps it, can put at a position the chain of a history that was left, and the repository is then blocked. A cache before the bucket that answers with an old record breaks the lease; the startup probe finds one that is there at start.

**What the rule takes on trust.**

- A GET never answers with an older object than one already replaced. `serve` and `init` probe for that at start.
- A PUT that was given up lands within 30 s, or never. That is what a takeover leaves between the end of the last lease and its first write. The network can break it, as above.
- The commit of a transaction that only took `FOR KEY SHARE` waits for the synchronous standby, as a write's does. Where the row is missing it does not, and there is nothing to key.
- A row comes from the database that the oid and system identifier read with it name. With `ownership.system_identifier` configured, only the oid is read.

**What the model does not cover.** Two sessions beating with a restored record: a search of it that kept only hashes of its states reached 2.2 billion states without a finding, and did not end. A second restore. Pooled connections that reach different servers, with the mark and more than one position. A walk that judged rows from one server and blocked on another was found there, outside the model. So, on one server with its tables put back by hand, was an `ensure` that keyed two histories.

An old primary left up that still acknowledges commits is not solved. Its acknowledgements say nothing of the new primary, so replicas can write there and lose those writes, and the ledger can key a position that the new primary never had. Stop it, or cut it off, before the promotion.

**Other writers of the bucket (decisions 8 and 10, built in PR 4 and PR 6).** Each follows the rule above for acting on what Postgres says.

- `repo-reset`, between its steps 1 and 2, commits under `FOR KEY SHARE` and checks the lease. So does `restore-finish` on its own database.
- Each batch of the collector commits the transaction that chose its keys, then checks that the lease has at least 10 s left, then deletes. Nothing waits to see the generation advance.
- The testing hook `restore` keeps `store_meta`'s owner columns.

**What the fence assumes about the database.**

- *A failover must guarantee* that the new primary holds every commit the old one acknowledged, and that the old primary acknowledges none after the promotion. So replication is synchronous, the standby promoted has every acknowledged commit, the one furthest ahead where a quorum is used, and the old primary is stopped, or cut off from every replica, standby and other reader of its log, before every promotion. The one exception is a single synchronous standby that is itself promoted, where nothing else that streams from the old primary matches its `synchronous_standby_names`, `pg_receivewal` and `pg_recvlogical` included: that leaves the old primary nothing to acknowledge its commits. A failover that loses a heartbeat's commit whose PUT landed leaves the database behind the record, and the store locked out, as decision 8's recovery describes.
- *The store checks* that every connection of the service, `migrate` and `init` accepts writes (`target_session_attrs=read-write`). That refuses a hot standby. It does not refuse an old primary that still runs, which accepts writes too. Its rows stop covering the record once the new primary's beats are heard.
- *The store does not check* whether another server still acknowledges commits, or whether a promoted standby holds them all.
- *Nothing cancels a waiting `COMMIT`.* `statement_timeout` is not armed while one waits, and the store sends no cancel request. A cancel request or `pg_cancel_backend` from anyone else is answered with success and a warning, though no standby has the commit, and the store does not read the warning. Emptying `synchronous_standby_names` and reloading answers every waiting commit with success, and no warning. It is a way out of a lost standby and never a step after a promotion. Replication is asynchronous from then on, so the old standby has to catch up before it is promoted. An operator who has to free one waiting session ends the backend with `pg_terminate_backend`, which closes the connection and leaves the commit unanswered.
- *An operator stops an old primary*, or cuts it off, before every promotion but the exceptional one, and after that one too. An old primary acknowledges again when a second standby, or another reader of its log that matches its list, is attached to it, when its `synchronous_standby_names` is emptied, or where replication is asynchronous. Nothing fails there, so no replica leaves it: each write made there after the promotion is lost. In the exceptional case an old primary left running acknowledges nothing, so nothing read there is acted on in the bucket.

A primary with `default_transaction_read_only` on, which some services set when a disk fills, is refused as a standby is: it serves nothing, reads included.

**The database role (decision 3).**

- It needs `CONNECT` on its database, and `USAGE` and `CREATE` on the schema its tables go in, and it owns those tables: every start runs the migrations. A login role that switches to it with `ALTER ROLE … SET role` works.
- It needs `EXECUTE` on `pg_control_system()` (or `ownership.system_identifier`), which every role has unless it is revoked.

**The ledger (decision 8).** After a hand rollback that keeps `ledger_heads`, the slow path's range `(mark, p]` is empty when `p` is at or below the mark, so the position would be shown with no check.

- When the chain at the mark does not match, `ensure(p)` first walks down from `min(mark, p)` with GETs. A key with another chain is a conflict. A key with the same chain is the new lower bound. A missing key means keep going. It then keys upward from there.
- The walk's rows are judged as a window's are: a replica with a lease reads them from a row that covers the record, and commits the read before it compares a row with its key. Judging only the block's own transaction is not enough, since the chains can come from one server and the block can land on another.
- Each window starts at the last position keyed, and the chain read there must be the one keyed. A chain commits to all below it, so another one means the history moved under the call. The call answers `UNAVAILABLE`, and the next one finds where.
- The mark moves by compare-and-set, and may go down.
- `ensure(p)` answers `UNAVAILABLE` unless it keyed every position through `p`. The database may have lost rows between the read of the head and the read of its chains, and a gap ends the keyed run.
- A replica that is not owner-valid only GETs, and never raises the mark. Sequence 0 needs no key. The owner check runs before each PUT attempt.
- A conflict blocks the repository only while the replica's lease runs; else the call answers `not_owner`. Without a lease no row has been judged and nothing committed after the read, so what the replica read may be an old primary's, and its `UPDATE` could reach the new one.
- A read waits 7 s for the database at each step, and closes a connection that has not answered: a server that has stopped answering enforces no timeout of its own, and a commit has none. The block is waited for that long too, and then the call answers `UNAVAILABLE`. So is the mark, which only saves the next caller work: the position is shown whether or not it was set. A write that is not waited for keeps its connection, as above.
- `ledger_heads` records no epoch. Whatever raises a repository's epoch (PR 4) resets that repository's marks in the same transaction, or the fast path would show a position that has no key under the new epoch.

**`init` (decision 8).** `init` commits `store_meta` at generation 1 with its `write_id`, then creates the record, then the epoch marker, then the first signing key. Before the record it commits the row again, with `synchronous_commit` on whatever the role says: a row that a stopped `init` committed, and no standby acknowledged, is visible on the primary alone, and a record made from it would be refused for good by a standby promoted without the row. Run again after a failure, it finishes what is missing, only for the database the record names. It answers "already initialized" only when nothing is missing. Where the record names this database under another `ownership.instance`, `init` and a replica both say so and print the record's identity, instead of "already initialized" from one and "run `reef-store init`" from the other.

**Sessions and TLS (decision 3).** The migration runner and the sessions that `init` and `key` hold locks on have no statement or lock timeout: a replica waits for the one ahead of it however long that takes. `database.tls = "require"` verifies the server's certificate chain and host name.

**Time limits (decisions 3, 8 and 13).** A statement's timeout is the server's, so it ends nothing when the server stops answering. The replica keeps limits of its own.

- A whole turn of the heartbeat has 20 s, so no await inside it can outlive that. A turn that runs out closes its session, and the model lets a beat stop at any point.
- Each step on the lock's session has 7 s, past the server's `statement_timeout`. A step still unanswered then, a commit among them, is given up with the session.
- The record's GET and PUT are one attempt of 5 s each, in two slots of their own beside decision 13's 64 bucket requests, so a replica's other requests cannot hold up its lease or its heartbeat. A renewal then reads the row, which has 5 s. One that runs out closes its connection and every idle one, and the next still renews the lease in time.
- A call waits 7 s for the ledger's transaction around a read of chains, its commit included. Then every idle connection is closed and the call answers `UNAVAILABLE`; the transaction keeps its own connection, as the writes below do.
- The next beat starts 10 s after the last one that advanced started, so that a slow PUT does not push it back. A beat that fails is retried after 6 s: longer than a poll, so that another replica can take the lock meanwhile.
- The lock session sets `idle_session_timeout`, `idle_in_transaction_session_timeout`, `statement_timeout`, `lock_timeout` and TCP keepalives, so that a stalled holder gives up the lock. These serve liveness only. No safety rule depends on them, and no timeout ends a commit that is waiting for a synchronous standby.
- A replica whose heartbeat or poll loop has ended, as after a panic, can no longer renew its lease. `Store::stopped` returns an error then, on which `serve` (PR 2c) exits.
- Making a connection, with its TCP handshake, TLS and startup exchange, has 10 s. What is sent on it afterwards, such as a migration's wait, is not bounded by this.
- Every connection sets TCP keepalives and `tcp_user_timeout`, and a request waits 2 s for a pooled one.
- A connection whose caller stopped waiting for an answer is closed, not returned to the pool, unless it carries a write.
- A statement that commits runs in a task of its own: a creation, the ledger's read of chains, its mark and its block. It keeps its connection until Postgres answers or the record shows that the database has moved on. Postgres goes on waiting for a standby after its client has left, so a connection closed when the caller left would leave its server process behind, and callers that retry would use up the server. Together these hold at most half the pool; one more waits 2 s for a share and is refused with `UNAVAILABLE`, `cause` `writes_waiting`. A pool of one connection has no half to leave to reads, so `database.max_connections` is at least 2.
- The database has moved on when the record has advanced two generations past the one the replica knew when it sent the write. A standby acknowledges in log order, so a write still unanswered after two later beats were acknowledged is not on the server that beats. Its connection is closed, with no cancel request, and its caller's outcome is unknown. With the standby gone no beat is acknowledged, so the record stands still and nothing more is given up. After the exceptional failover that leaves the old primary up, the writes waiting there hold their share until then, and a create that finds no share is refused for up to about two beat intervals: in the pair run that asks from the promotion on, the two replicas' first creations on the new primary were made 25 and 35 s after it.
- `commit` has no timeout. A caller that stops waiting, or loses the connection, while a synchronous standby has not answered does not know the outcome: it is unknown, not failed, and a retry has to find what was committed.

**The key commands (decisions 11 and 14).**

- `key rotate` opens the current key before it writes, refuses when it cannot, and seals the new key under the KEK that opened the old one. Without this, a host with another KEK, or one that lists a new KEK first before the replicas hold it, retires the key and no replica starts again. `--lost-kek` is for a KEK that is gone: it retires the key unopened and seals under the first listed KEK.
- This replaces decision 11's "The first is current". The current KEK is the one the current signing key is sealed under. The first listed KEK seals a new store's key and is where `key rewrap` moves every key; no other command moves them.
- `key rewrap` leaves a retired key that no listed KEK opens, names it, moves the rest, and exits 2. A current key it cannot open stops the whole run.
- `init --create-kek` creates the file only after it has found no signing key and no other store. The key is written under another name and linked into place.
- `key rotate` and `key rewrap` refuse a database newer than the build, as `migrate` and `init` do.
- A command has no token, so its audit event names the command.

**The schema (decision 4).**

- `objects` gains an index on `(repo_id, segment_id)`, for its foreign key to `segments` and the collector's `NOT EXISTS`. Without it each segment row deleted reads the whole table. *(On `segment_id` alone: see the amendment of 2026-12-31.)*
- `store_meta` holds `owner_write_id` beside `owner_generation`, in place of the pending pair, and gains `takeover_owner_id`, so that a takeover that stops after its PUT can recognize its own record (PR 4).
- A `CHECK` holds the four `blocked_*` columns all set or all null.
- `gc_state` has no `last_run_at` or `last_deleted`: nothing reads or writes them.
- `attestations` gains `certificate_added_at timestamptz`, when the store first held the row's certificate, NULL exactly when it holds none. A later put may add a certificate, and one that arrives after its authority's key was stolen can be backdated; only the arrival time tells it from one that came before.
- `attestations.chain` is replaced by `attestation_log (repo_id, sequence, chain)`. An attestation that gains a witness, a certificate or a change id moves to a new sequence, and the chain at the old one must stay for the ledger to compare. This removes decision 8's special case for attestation sequences with no row.

**Decision 11.** `reef_store::keys::Signer` is added with its first caller (R4.11, R4.12), not in this part.

**The S3 server and the test names (decisions 16 and 17, and "Open questions").** The `store` job runs versitygw, not MinIO, whose images can no longer be pulled. R4.18 chooses the S3 server of the reference deployment. `conditional_writes_against_the_service` is in `tests/bucket.rs`, not `tests/repository.rs`.

## Amendment, 2026-12-30 (R4.02 PR 2c-1): the first key, the authorizer and a lost KEK

**Only `init` makes the first signing key (decision 11).** Decision 11 has `serve` or `init` make it at first start. `serve` makes none. A store whose key row is missing, because the database is the wrong one, was restored from before the key or lost rows, would be given a new identity without anybody asking for it, and clients may have pinned the old one. `serve` on a database with no signing key exits 2, makes no table in it, and says to check `database.url` first and to run `init` again only where `init` did not finish. The TLS identity is still made at the first `serve`, under the KEK the signing key is sealed under.

**What `allow` is asked (decision 12).** `Authorizer::allow` takes a `Resource` in place of an optional repository id, since `None` meant two things: not read yet, the whole store, or this repository. The layer asks about a request it has not read; the handler asks again about the store or the repository before it answers. A handler reaches a repository through one function that asks, and what reads or writes a repository takes the value only that function makes. A repository the authorizer hides answers as one that does not exist, after the same read of the database. `AuthError` gains `NoRole`, answered `ROLE_REQUIRED` with metadata `role` and, for a role on one repository, `repository`, and `Hidden`. `ROLE_REQUIRED` is a reason this package did not have; it changes no message, so `STORE_REVISION` does not move, and `ScopeAuthorizer` never sends it.

**A name that is taken.** `CreateRepository` asks about the whole store before it looks the name up, so a caller who may not create learns nothing about it. A name whose repository the authorizer hides cannot be answered as free: it is `ALREADY_EXISTS`, `REPOSITORY_EXISTS`, with nothing about the repository, in either object format. So a caller who may create repositories can learn that a name is taken.

**A lost KEK (decisions 11 and 13).** The generated TLS identity is sealed as the signing key is, so with its KEK gone no replica would start. `key rotate --lost-kek` also deletes a sealed identity whose KEK is not listed, after printing its pin, and the next `serve` makes a new one, which every client has to pin. A row under a listed KEK that does not open, or opens to what is no key, is damaged: nothing deletes it, and `serve` says so and how to clear it.

**Loopback until PR 2c-2.** Until the listener has decision 13's PROXY protocol, caps, backoff and 30 s limit, `serve` refuses every address that is not a loopback address (exit 2). It listens on every address `listen.address` names that the machine has, warning of one it lacks, as `::1` where IPv6 is off, and does not start where one is taken or none is there.

**A revocation holds by refusal (decision 12).** A replica remembers when the last good read of the tokens began, on the store's clock. When that is more than 18 s ago, it answers every call `UNAVAILABLE` with `retry_after_ms` and `cause` `tokens_unread`, before it looks at the call's token, until a read works again. No token is accepted on older knowledge. So where the reads reach the database that is written, a revoked token stops working within 30 s: a notice (1 s), the interval (5 s), a read (5 s) and the limit (18 s) are 29 s, and the limit alone would do. The one exception is a failover that leaves the old primary up with no new connection possible, where it can work for about 53 s. The age is judged as a call arrives, so a call already accepted finishes; PR 4's streams have to end on it too. This is for the store's own tokens, not for an authenticator a server is given.

A read has to reach the database that is written. A server that a failover leaves up keeps the connections made to it and answers them with the tokens as they were. So the reading keeps no connection: each pass makes its own, which goes where the database's address points. The tokens are read beside the `store_meta` row, in one transaction, and while the replica has a lease the row has to cover its record (decision 8), or the read has failed. So a replica with a lease whose database lacks the record's last commit, a restored or rewound one included, refuses every call and not only writes. A replica without a lease has no record to judge a row by, and reads over a new connection only. The exception. With a lease, where no new connection can be made, as when the new primary has no slot left, the read takes a pooled one, which can still be on the old primary. It does so only while the record has changed in the last 30 s. Closing the idle connections is not enough: a busy replica's are in use at that moment, come back to the pool and are read again. A revoked token therefore works at most about 53 s: up to 5 s until a poll hears the record's last change, the 30 s it may then stand, and the 18 s the tokens stay good. Each second the bucket does not answer those polls adds one. All of this is for an old primary that can acknowledge nothing, as this decision requires of one left up, and for a `database.url` that reaches the new primary. One that still reaches the old one, as a URL naming both servers can, reads the old one's tokens: with a lease until the record moves on the new one, and without a limit while the replica has no lease or where no replica can move the record.

The tokens and the signing key are read on a notice and every 5 s, and a read that fails is tried again within a second. The reading has a connection of its own where one can be made, so that requests that hold every pooled connection do not delay it, and takes a pooled one where Postgres has no slot for another.

**Time (decisions 5 and 13).** One bucket operation, its retries and a conditional write's read back included, ends within 25 s, where it could take about 61 s, so that a call's caller reads that the bucket did not answer rather than that the call ran out of time. A client waits 35 s for a call, longer than the server's 30 s.

**The ledger's mark (decision 8).** It is set after each window of positions, as well as at the end, so that a call that is cut off keeps what it keyed. Each window's mark is set only while the lease that window was read under lasts.

**What an error repeats.** At most 256 bytes of a caller's own text, with its control characters escaped. A message travels encoded in a trailer several times over, and a 4 MiB repository reference was answered with 95 MB.

## Amendment, 2026-12-30 (R4.04 PR 1): `ConfirmObjects` on the server

[0127](0127-store-protocol.md) added `ConfirmObjects`. The server does not serve it yet: it serves no `ObjectService`, and its PR 3 answers this call `UNIMPLEMENTED` until PR 4 has what it reads. PR 4 builds it.

**Decision 7 gains the call.**

- It is owner-only, although it writes nothing: a copy of the database can hold refs, anchors and rows that the owner has since changed, and a promise made from it would be false. A replica that is not owner-valid refuses it with `UNAVAILABLE`, metadata `cause` `not_owner`, and a blocked repository refuses it as it does every call.
- Its `head_sequence` is a shown position, so the ledger holds it before the answer leaves (decision 8, G1), as for `ListRefs`.
- It reads rows and walks nothing. A row with `anchored` set is `ANCHORED`, any other row is `TEMPORARY`, and no row is `NONE`. It extends no `retained_until`.

`anchored` means that a ref has reached the object (decision 6), not that one reaches it now: a ref deleted or moved back leaves it set, and a `UpdateRefs` that fails after anchoring sets it with no ref at all. The answer is still true while nothing removes an anchor, because an anchored row is never collected.

**Decision 18, R4.08.** Once anchors are removed, `ANCHORED` may be answered only for what a current ref reaches, or for what is certain to stay a full retention window from the answer. The column alone will not do: an object that left its last ref 23 hours ago is still anchored under decision 18's rule, and could be collected an hour after a client was told to rely on it.

**Decision 17 gains three cases**: `a_have_skips_an_equal_file` (served from PR 3), and `anchored_outlives_its_ref_by_the_window` and `a_reader_may_confirm`, which need the collector's hook (PR 6). The second tests the promise and not how a store keeps it, so it is the one that holds R4.08 to the paragraph above.

## Amendment, 2026-12-30 (R4.02 PR 2c-2): the listener's bounds and the ops port

**Backoff slows an address down and does not shut it out (decision 13).** Decision 13 closes every new connection of an address in backoff, for 60 s doubling to an hour. A client behind the address that had shown no token in the last 10 minutes could then not connect to show one. It took no attacker: one machine behind an office address that kept retrying with an expired token shut out everybody who opened a laptop after ten quiet minutes, for up to an hour. Decision 13 promises that this cannot happen, and "per-address backoff alone" was rejected for this reason.

A token's secret is 32 random bytes (43 characters, 256 bits), so backoff protects nothing from guessing. It saves handshakes and log lines. So:

- in backoff an address gets **one new connection a second**, and its others are closed before TLS;
- a connection refused a token while its address is in backoff is closed about a second later, after the refusal has reached its client;
- a live token on any connection of the address ends the backoff at once;
- a backoff lasts 60 s and **does not double**. With new connections held to one a second however long it lasts, doubling saved at most the ten refusals that start the next one.

One a second, and not one every two: a client retrying twenty times a minute then takes one place in three, and two such clients still leave a neighbor one in three. One handshake a second from an address costs the server nothing that matters.

What remains is a neighbor that floods on purpose. It takes every place a second, as it can take the address's 256 connections and 64 handshakes. That lasts while the flood does. [store-server.md](../store-server.md#backoff) says how the operator ends it.

**What else decision 13 needed.**

- **Handshakes per address.** 256 under way at once, shared by all, let one address that opened 256 connections and sent nothing hold every slot, with everybody else waiting in the kernel's backlog. One address now has at most 64 under way or waiting, and accepting never waits: a connection over a bound is closed at once.
- **Open files.** A replica with fewer descriptors than connections could be filled until it could open no connection to read its tokens over. It raises its own limit, and where that is not enough it takes fewer connections and lets no address hold more than a quarter of them.
- **A revoked token's connections.** A connection that showed a token that has since been revoked or expired is back to having shown none, and closes 30 s later. Without this, a token could keep the connection table full after it was revoked.
- **An open connection vouches.** An address with an open connection that showed a live token is not backed off, however long ago the token was last used.
- **Per repository.** The only write served today is `CreateRepository`, counted by the name it asks for. The fetch streams' caps come with the fetch streams.

**A connection with no live token is read only so far (decision 13).** With up to 1,100 streams and 16 KiB of headers on each, a connection that showed no token could make a replica hold about 11 MiB for its 30 s, and 4,096 of them tens of GiB. HTTP/2 lets a server lower its stream limit for one connection, but neither `tonic` nor `hyper` does. So until a connection shows a live token its first 8 requests and 32 KiB are read, and nothing after. What is left unread waits, so a client that sends a burst as it connects loses none of it. A connection still full a second later with no live token is closed, because what it goes on to send fills the kernel's buffers instead, about 2 MiB a connection on macOS. The store does not set the size of those buffers. 4,096 connections with no token then held under 1 GiB of the server's own memory, measured on macOS. A client with a dead token gets 8 answers on a connection rather than as many as it asks for.

**The layers, the ops port and readiness (decisions 13 and 14).** The metrics layer is outermost, so that a call refused for its token or its token's age is counted. The refusal counter and the per-token cap are one layer outside authentication. The ops port holds 64 connections, 8 per address, each for 10 s. Readiness also fails while the tokens are too old to judge one, since every call is refused then. It reads the database over a session of its own, so that a full pool does not take a replica out of service. `reef_store_feed_connections_total`, which counts the connections made to listen, replaces decision 14's `reef_store_feed_reconnects_total`. The metrics of parts that do not exist yet come with those parts, and the rest of decision 14's list with the pull requests the brief names for each.

**The notice connection is tried again within a second (decisions 9 and 14).** Readiness waits for it, and its wait doubled to 30 s, so a replica stayed unready for up to that long after its database was back. It now doubles to 1 s, and each wait is cut by up to half at random.

## Amendment, 2026-12-31 (R4.18): a restore leaves the bucket alone, and what it must not take back

Recoveries run against a real Postgres, its log archived, and a versioned S3 server showed three things decision 8 does not cover: a token revoked after the restore point works again; a signing key retired after it is the current key again, and its replacement is gone; and a replica given the store's database and a copy of its bucket serves, and writes the copy. They also showed that no bucket moment needs to be chosen. The split and the tests are in [R4.18's brief](../dev-tickets/phase-4/R4.18-store-backup-and-restore.md). R4.18's PR 1 builds the parts about `home` and `meta/kept/`; `restore-check`, `restore-finish`, the hold and the new bucket are built by its later pull requests.

**The restore rules (decision 8, "What R4.18 must keep").** Rules 1, 2 and 4 are replaced:

- **The bucket is left alone.** The database is put back to a moment, and the collector's window is what keeps the segments it names. Segments missing for another reason are brought back one by one from the bucket's versions.
- **What proves a restore is a comparison, not a calculation with times:** every segment the database names is in the bucket, with its size. `restore-finish` looks after its takeover's 60 s wait, when the old owner can no longer delete, and stops with nothing decided if something is absent. "Restore only to a point within the window" is then advice: it says when the comparison is likely to pass. A long outage does not spoil a restore, since nothing is deleted while no owner runs.
- **Nothing is deleted for the window plus `gc.skew_margin` after a restore**, so that a second restore, to a later moment, finds the bytes of rows that were pending at the first one's.
- Somebody whose provider can only put a bucket back to a moment keeps rules 1, 2 and 4 as they stand. Rule 3, that every restore ends with `restore-finish --takeover`, stands for everybody.

**The record names its bucket (decision 8, the fence).** `meta/owner` gains `home`, what its writer calls the place it lies in: `{address}/{name}/{prefix}`, of `bucket.name` and `bucket.prefix`, the address being `bucket.instance` or, without one, the endpoint's `host:port` (the host in lowercase, an IPv6 address in brackets in its shortest form, and the scheme's port where the endpoint names none). Every store keeps it in its bucket, so its form does not change. It is compared wherever the database's identity is: a record with another `home` gives no lease, no beat and no note. `serve` and `init` refuse it (exit 2), naming both. A record with no `home`, as an older build writes, is taken as it is, and the owner's next beat fills it in. So a copy made before any beat of this build cannot be told from the store's files. An older build reads a record with `home` and ignores it, and its beats drop it.

`bucket.instance` stands for the address alone. Two replicas that reach one bucket by different addresses need one `instance`, and a copy under another bucket name or prefix is refused with it set. A store moves to another place on purpose, before `restore-finish --new-bucket` exists, with every replica stopped, by taking `home` out of the copied record and deleting `meta/owner` from the old place, so that no replica takes the old files for the store's.

**Notes that a restore cannot take back (decisions 11 and 12).** Under `{prefix}meta/kept/`, which nothing deletes:

- `token/{token_id}`, `{"revoked_at_ms"}`. That the object is there is the whole note: its body is not read.
- `key/{key_id}`, `{"public_key", "sealed_pkcs8", "kek_id", "created_at_ms", "retired_at_ms"}`, the `signing_keys` row, sealed as there. A retirement in a note is never taken back.
- `window`, the retention window, the longer winning. `retention set` writes it (R4.02 PR 6).

**Who writes them.** `token revoke`, `key rotate` and `key rewrap` write after the database, so a leaked token stops working whether or not the bucket answers. Each succeeds only once its notes are written, and otherwise exits 1 saying that the database has the change and that a restore would undo it. A replica writes the notes its database calls for and the bucket lacks, beside what it serves, 16 at a time, trying again after a failure: an older store has one to write for each token it ever revoked, which must not hold up its start. A token that has expired gets none, since a restored row still says when it expired. Until a revocation's note is written, a restore of the database to before it brings the token back: that is the one gap, and the log says when it opens, and once after each start before what time every revocation has its note. The list of notes is read before anything is served all the same. Either writes only where the database owns the bucket: the record names the database's identity and the bucket's `home`, and the database's row, read after the record, covers it. So a command run on a scratch copy of the database, or on a restored one, writes nothing, with one exception. A physical copy (a base backup or a volume snapshot) keeps the system identifier and the oid. Given the store's `ownership.instance` while the store is stopped, so that no heartbeat has come since the copy was taken, nothing tells it from the store's database: a command run on it writes its note, and a replica of it would be the owner. While the store runs, a heartbeat closes this within about 10 s. It is the known limit of two databases with one identity (decision 8). A key's row is read after its note, so that a command held up between the two never puts an older row over a newer one.

**Who reads them.** `serve` lists `meta/kept/token/` at its start, before it serves, and refuses those tokens whatever its database says, which closes the time before `restore-finish`. A replica that cannot list them does not start. It warns where its current signing key has a note of a retirement.

**A replica that runs through a restore.** Stopping every replica is the first step of a restore, and one left running must not take a revocation back either. A revocation is final, so a replica remembers every token it has ever known to be revoked, from a note or from a read of the table, and refuses it whatever a later read says. One it never read it finds in the notes: it lists them again after its notice connection is lost and made again, before it takes tokens read since, and before every read while nothing listens. Where the list cannot be read, the tokens are not taken. They age, and past 18 s every call is refused `tokens_unread` (the amendment of 2026-12-30), so a restart of Postgres while the bucket is away refuses all calls until the bucket answers. `restore-finish` applies the notes in the transaction that commits the owner fields.

**What the bucket's credential can now do.** Its holder can write a note that revokes a live token, which is less than it could do already. No note makes anything work again. The sealed signing key is in the bucket too, under the same KEK.

**A KEK that leaked.** List the new KEK first on every replica, run `key rewrap`, then `key rotate`, in that order. `rewrap` moves every key and note to the new KEK, but old object versions and old backups stay under the old one until they expire, so the key they hold has to be retired too. `rotate` seals the new key under the KEK of the one it retires (the amendment of 2026-12-29, "The key commands"), so run first, or alone, it puts the new key under the leaked KEK, in the database and in its note. `rotate` keeps that rule, since a key sealed under a KEK that some replica lacks stops that replica, and nothing in the database says which KEKs the replicas hold. Neither command replaces the generated TLS identity, whose private key an old backup also holds.

**Settled.** `pg_upgrade` does not keep the system identifier: from one new cluster to another on Postgres 19, the identifier became the new cluster's and the database's oid stayed. A major upgrade ends with `restore-finish --takeover <owner_id> --same-history`.

## Amendment, 2026-12-31 (R4.02 PR 3a): the upload paths

What building `CheckObjects` and `PutObjects` settled or changed.

**What is extended (decision 7).** A call extends only rows that are not anchored. An anchored row is never collected, so writing it would only make dead tuples. Such a row still counts as held. R4.08, which un-anchors, has to keep what left a ref for one window.

**What a put of a held object does.** A part of an object the store already holds extends it, since the answer reports it, and drops the caller's partial upload of it. After its parts, `PutObjects` walks the incomplete objects it answers for, as `CheckObjects` does, so that putting a parent again after its closure arrived answers `COMPLETE`, as `MemoryStore` does.

**When a writer reads the clock (decision 10).** Each write transaction reads the clock after it holds the fence, and judges by that what had expired, so a call that waited, or whose machine slept, does not judge by when it began. The 5 minutes of `gc.skew_margin` therefore cover the difference between the clocks of replicas and collector, and the time from that reading to the commit. A commit that waits longer than that on a synchronous standby is not covered while the collector's mark takes no fence: PR 6 closes it by reading `t0` while it holds the exclusive fence, which it then releases. Every transaction before that reading has then committed, and the margin covers clocks only.

**A walk answers for each root (decision 6).** The core's `ClosureWalk::whole` lists every object whose closure the walk found whole, whatever holes other roots have, and the flags of all of them are set. A call that loses the insert of an object to another writer sets the flag it computed on that writer's row, in the same transaction, so that no commit leaves a `complete` row naming one that is not.

**What bounds a walk.** A walk reads at most 10,000 objects below those it was asked about, which do not count, and at most 16 MiB of encodings, the widest object, because it holds their edges while it walks. A replica runs 2 walks at once. A call waits 1 s for a place and then answers `PRESENT`, as it does for what a walk does not reach. A walk copies no edge list, takes time in proportion to what it reads, and runs on the blocking pool.

**The completing part (decision 5).** The parts are read and the object verified before the pending segment row is inserted, so an object that does not verify leaves no row. The row is still committed before the PUT. The second transaction asks only that the upload is still there, not that `received` is unchanged: the bytes it commits were verified against the id, whatever the upload holds by then. A replica assembles 2 objects at once, not 16, and each keeps its place until its call has walked it, through a commit that goes on after the caller hung up.

**What these take (decision 10).** Decision 10 sizes a replica at 2 GiB, up to 1 GiB of it for a collector's mark. With trees of 16 MiB and 390,000 entries, on a release build, 4 assemblies and 4 walks of 32 MiB peaked at 1,255 MiB, which does not fit beside the mark. A walk's memory follows its byte bound. With 16 MiB, 2 walks and 2 assemblies peaked at 622 MiB, and 4 of each at 904 MiB. Those are peak footprints on macOS, of a load in which most assembling calls were refused and did not try again. Retried until done, 2 and 2 peaked at 1,174 MB, with about 424 MiB in use. The amendment of PR 3b says what these figures do and do not tell about a replica. What calls in flight decode of whole objects is not in these figures.

**Quotas (decision 10).** The bytes of pending segments count against `unanchored_bytes`, since the bucket may hold them; the orphan sweep (PR 6) frees them. The bytes of dead segments do not count yet, which S-436 names and PR 6 decides. `partial_bytes` does not refuse a call that carries no whole object and whose every part asks what is held (empty, at offset 0) or ends its object: finishing an upload is what frees its bytes, and a client asks before it sends the last part. The other quotas do.

**What a refused `PutObjects` keeps.** Sizes of parts that cannot go together are refused before anything is stored. What fails later keeps the whole objects and earlier parts, and `MemoryStore` does the same.

**The schema.** Migration `0002_objects.sql` widens `objects.parent_count` to `integer`, since a commit of 16 MiB can name about 524,000 parents. It also leaves `objects_by_segment` with the segment id alone, which finds what the foreign key and the collector ask. With the repository in it, the planner used it for lookups by many object ids, taking one scan of a repository for cheaper than a descent for each id, and for one row of a repository it had no statistics for. Without statistics for a repository, the collector's own lookups by segment now read the repository instead; PR 6 keeps them on the index.

**Not set yet.** `objects.generation` stays `NULL`: the fetch planner computes generations from parents. *(Replaced: see the amendment of 2027-01-01 for the commit plans.)*

## Amendment, 2026-12-31 (R4.02 PR 3b): the download streams

What building `FetchObjects` and `FetchCommits` settled or changed.

**Planned, then sent.** A stream first makes the whole list of ids it will carry, from rows, with the bytes of trees and chunk lists alone and no bytes for a fetch with no closure. Then it reads, hashes and sends a frame's objects at a time. So the first frames list what is missing and the last one says `done`, as `MemoryStore`'s do. The price is that the first frame waits for the whole walk: about 3 s for a million files on a Mac. An object whose bytes are gone or not its own is listed in `missing_ids` of a later frame, and counted. A frame lists at most 16,384 missing ids, so that it stays under the 4 MiB a client decodes.

**A resume is into the same plan or none.** The plan is made again on resume, so a token carries its position and a digest of the plan up to it. Where the new plan differs before that position, or is shorter than it, the stream's first answer is `INVALID_RESUME_TOKEN`, and the client asks again for what it lacks. Without the digest a stream could end `done` without an object that it had neither sent nor listed: one that an upload moved before the position, or one lost with the tree that named it. An id found unreadable while sending is listed in the next frame, ahead of the ids the plan lacks, so that no token passes it first. Both stores do this, and three conformance cases hold a later store to it.

**Frames of 512 KiB.** A served store bounds a frame's whole objects at 512 KiB, or one object that is larger, where `MemoryStore` takes 3 MiB. A stream has several messages' worth of buffers under way, each as large as its largest. An object over 1 MiB still goes in parts of 1 MiB.

**The walk is bounded.** A tree met again with the same prefixes and the same have trees below it is not walked again: before, 40 trees that each named the next twice made 2^40 visits, in `MemoryStore` too. A file found absent is not asked for again. The walker looks ahead through the trees it has, so one round of reads asks for what they name, at most about 1,000 objects, and it keeps what the walk comes to first: 3,000 directories take about 13 rounds, where one round a directory made an ordinary repository take seconds to start. A walk looks at no more than 67,108,864 tree entries (`limit` `fetch_walk`), since haves made against stored trees can still multiply the visits. Each round counts as 16,384 of them, for the query and the bucket reads it costs whatever it holds, so a walk has about 4,000 rounds. That is a tree about 4,000 levels deep, deeper than a path of 4,096 bytes can name. Looking ahead runs off the threads that serve and counts too, 16 places as one entry: counted in full it would refuse wide histories. The bytes of a tree or chunk list count 1 for 256, and 1 for 16 when it is read again, since one stored tree named under thousands of prefixes was otherwise read for almost nothing. Where a directory is too wide to look past, what lies behind it waits for the walk, so that a history of such directories reads each tree once. With these weights one call still walks about 2 GiB of trees: a clone of 2,400 directories of 22,000 files, as `CLOSURE_TREES`, passed at 2.1 GiB of trees and took 5 s on a Mac, and one of 2.4 GiB was refused. With `CLOSURE_FILES`, memory ends a clone much sooner: one root of 2.09 million objects was planned, and one of 2.10 million was refused for good with `fetch_memory`, since the list of ids doubles its space at 2,097,152. The root trees of 10,000 commits in one call take about 270 rounds where each commit changes a file 8 directories down, and about 850 at 30 down.

**Bounds (decision 13).** 16 streams per token and 64 per repository, held until both the response body is gone and the task that made its frames has stopped. The replica's streams hold at most 320 MiB between them, half of it for one token: each counts as 4 MiB, and its plan and a large object it is sending are added (`limit` `fetch_memory`, refused at the start or while it runs). A plan is wide when one round of it spans 1 MiB of segments, or it holds 24 MiB; 2 wide plans run at once on a replica and 1 for a token, and one that waits 30 s for its place is refused (`limit` `fetch_wide`). A round reads at most 8 MiB of segments, the gaps it reads through included (gaps of 64 KiB or more are not read), and 128 MiB of trees may be read and decoded at once, a round counting what it reads. *(Added: one token's plans take at most 96 MiB of it: see the amendment of 2027-01-01 on the work of a tree walk.)* Wide plans take at most 96 MiB of that between them, so that one reading a large tree again and again does not hold every other walk. A round that the 8 MiB cuts short still takes over 100 small trees, so the histories above stay under the walk limit however their files lie; half the pool's connections serve the streams' reads, half of those at most for one token. The last 32 MiB of the 320, or a quarter of a smaller budget, is for a token that holds no more than 5 MiB, so that a small fetch gets through beside large ones. None of these waits is for a reader, and no database connection is held across a bucket read or a wait for a reader.

**A refusal that no wait clears is not retried.** `fetch_walk`, and `fetch_memory` where one stream alone would pass what any stream may hold, are `INVALID_ARGUMENT` with metadata `limit` and no `retry_after_ms`: a client retries `RESOURCE_EXHAUSTED`, and the same request would be refused each time. Every other refusal stays `RESOURCE_EXHAUSTED`.

**A commit plan is held compactly.** *(Replaced: see the amendment of 2027-01-01 for the commit plans.)* The planner holds each id once and parents as numbers. One token fetched a linear history of 1.46 million commits, and was refused at 1.47 million.

**A commit plan's queries are bounded.** *(Replaced in part: see the amendment of 2027-01-01 for the commit plans.)* A store takes at most 1,024 parents for a commit (ADR 0127's amendment of 2027-01-01), so one query follows them all. Only ids go through its recursion, so Postgres holds little of it and nothing on disk: a query that carried each commit's parents spilled to disk beside wide commits and slowed other callers' writes. Parents that are not stored count toward the query's rows, so it looks up no more ids than it may answer. Postgres ends it a second before the replica would give it up, so that none goes on after its place is free. A connection whose query was stopped before its last row is closed, not reused: the next caller would wait behind the rows still arriving. The rows are counted as they arrive, and every id asked for and parent named counts against the walk's entries.

**What ends a stream.** Once a second each stream asks what a call asks as it arrives: whether the tokens are too old to judge by (`cause` `tokens_unread`), whether its token still works (`STORE_TOKEN_INVALID`), and whether the authorizer still allows the repository. A stopping server ends them after `shutdown.grace`. A reader that takes no frame for 60 s ends its stream `UNAVAILABLE`, `cause` `reader_stalled`. The 30 s of a call cover the handler alone, not the stream.

**A stalled reader costs its connection.** `hyper` does not poll the body of a reader that has closed its window, so no ending reaches it and its body, its places and up to 2 frames stay. Where an ending is not taken the connection is closed, which ends its other calls too: after 5 s for a reader that stalled or a token that stopped working, and after 60 s for any other ending, since such a reader may be taking another stream of the connection. So a connection carries one party's calls.

**One assembly place a call.** PR 3a kept a place for each object a call assembled, so a call that ended three incomplete large objects was refused with nothing else running. A call now takes one place for all its parts, which run one after another, and keeps it until it has walked what it kept of them, still at most 16 MiB of encodings.

**Reads.** Any replica serves them, owner or not, since an id names one object; a blocked repository refuses them. A stream already open when its repository is blocked goes on to its end: a block is about what history was shown at a position, an id names one object whatever was shown, and nothing reaches a reader who could not have read it before. An object is read by its repository's rows and segments, so one that only another repository has is missing, as one nobody has.

**`complete` is the stored flag.** A frame reports the row's `complete`, and runs no walk: an object stored before what it names, and not asked about since, is reported without it, where `MemoryStore` reports it complete.

**Memory measured.** *(These figures and those of the commit plans are in one table on the operator's page. These were taken before commit plans stopped at the haves and before walks took places.)* On a Mac, release build, the peak footprint of a freshly started server:

| 64 streams (4 tokens) | Peak |
| --- | --- |
| of 40 objects of 200 KiB, read or not | about 210 MiB (one stream: 11 MiB) |
| of one object of 16 MiB | about 410 MiB (one stream: 65 MiB) |
| walking a tree of 16 MiB | about 500 MiB |
| listing a tree's 390,000 missing files | about 1.1 GiB (one stream: 124 MiB) |

These are peak footprints, and most of the last is memory the allocator kept after it was freed. Counted as bytes in use inside the server, large objects completing, walks and 64 such fetches together needed about 570 MiB. What the process keeps on top depends on the allocator: it was up to 1.66 GB in all on macOS. It is not measured on Linux, which is where replicas run. PR 6 measures it there, on a build with musl, before it relies on a number for a collector's mark beside it.

**A repository of a million objects**, 1,000 directories of 1,000 files, and 200,000 commits: a full `FetchObjects` took 6.6 s and added about 140 MiB, and `FetchCommits` of all the commits took 1.8 s.

**Not changed (issue #794).** The receive buffer of accepted sockets stays the system's. Uploads over one connection moved 227 MiB/s at no delay, 20 MiB/s at 40 ms of round trip and 8 MiB/s at 100 ms, which is the HTTP/2 connection window of 1 MiB. A buffer under that would lower it further, and on Linux setting one also ends the kernel's autotuning. What a smaller buffer does to throughput at a real round trip was not measured: that needs a delay in the kernel. The header list limit stays 16 KiB: the cost the issue gives was not reproduced.

## Amendment, 2027-01-01 (R4.03 PR 10c-2): what the attestation chain covers

Decision 8 says the attestation chain is over `(attestation id, witness key ids)`. Since [0127](0127-store-protocol.md)'s amendment for #747, and as `reef_store_core::attest::att_chain` computes it, the chain at a row's `sequence` is over the previous chain, the id, each witness's key id and envelope in stored order, the certificate, the issuer key, and the change ids in byte order.

Two things a listing carries are outside it: `added_at`, and the order the change ids are stored and listed in. Two histories that differ only there have one chain, so the ledger does not tell them apart, and a reader relies on neither as fixed by the chain.

## Amendment, 2027-01-01 (R4.02): commit plans that stop at the haves

A `FetchCommits` planned from the wants and the haves down to the root, since its order needs each commit's generation: one new commit cost as much as the whole history, and past about 1.46 million commits no fetch that reached them passed (issue #811). A query stopped before its last row also went on after its connection was closed, outside the pool (issue #815). What ADR 0127 decision 8 promises is unchanged: the same commits, in the same order.

**Generations are stored.** `objects.generation`, in the schema since 0001, is written by the statement that sets a commit's `complete`: the insert, or the walk that finds its closure whole. Every parent of a complete commit is a complete commit, so has one. It is one more than the highest of the parents', computed by the store from the edges it verified, and the parents are fixed by the commit's id: no client sends it, two writers compute the same, and it never changes. A commit uploaded before its ancestors has none until a walk completes it, and a plan that reaches it computes it from the parents, down to commits that have one. So the reference update needs no check of ancestry beyond `complete`. A database written before this amendment has complete commits with no generation, and what is pushed on them has none either, so a plan over them reads the whole history as it did: no store is released, and such a one is to be made again.

**The plan stops at the haves.** The walk goes down from the wants and the haves together, the highest generation first, and passes on to a commit's parents which side reached it; what a have reaches passes on only that. A parent's generation is lower than its child's, so every descendant of a commit has been passed when the walk comes to it: which side reached it is settled, and the walk forgets it. It stops once nothing ahead is wanted and not had. A commit not yet passed that a want reaches is then had too: the first commit not yet passed on the path from the want to it is ahead of the walk, so had, and everything under a had commit is had. Nothing in that assumes a have is an ancestor of a want.

**A plan with nothing to stop at.** With no have that the store holds a commit for, the plan is everything the wants reach. It needs no order while it walks, so it asks for its whole unread edge at once, as before this amendment, passes each commit as it arrives, and sorts by generation when it ends. It forgets a commit it has passed once no commit still to be passed can name it: each of those lies under one reached and not passed, whose generation is lower than every child's.

**What is read ahead of the walk by generation.** It comes to a branch that left long before it was merged one commit at a time, and a query for each is thousands of queries for a history of many such merges. So a query of such a plan starts from more than what is asked for: from every parent that a read row names, that has not been read, and whose child is near the walk. It follows no commit more than a window of generations below the walk: that commit is answered, so that its generation is known, and its parents wait until the walk comes near. What is read is held until the walk passes it, so a row is read about once. The window starts at 1,024 generations, doubles while queries answer less than half of what they may, and shrinks by a quarter when a full one does. The parents of at most 65,536 unread commits are remembered; the walk asks for one that was forgotten when it comes to it.

**What a plan costs.** With haves: what it sends, and what the haves reach above the oldest commit it sends. One new commit reads a few rows, whatever the history. An old branch beside a have at the tip walks the haves down to the branch point: time in proportion to the depth, and little memory. Stopping that walk early would send commits the client has, which decision 8 does not allow. With no haves: the whole ancestry of the wants, in the queries it took before this amendment.

**What is still too long.** The list of ids a stream sends is held whole, so `fetch_memory` ends a plan past what a stream may hold. One call sends at most about 4.2 million commits of a line. A clone of a history with many merges holds more, since branches that left long ago keep it from forgetting what it passed: one of merges of branches of 1 to 12 commits, each of which left the trunk up to 2,000 merges before, was cloned at 1.8 million commits and refused at 2.25 million. A client with haves fetches what it lacks however long the history is; a client with none cannot clone a longer history (issue #816). The walk looks at no more than decision 13's entries, 1 for each commit and each parent and 16,384 a query: an old branch beside a have about 16 million commits above it is refused `fetch_walk`. A plan is wide once it holds 24 MiB, as before, or has looked at 524,288 entries.

**The queries go through a portal.** The first of a plan with haves answers at most 64 commits and each after it four times as many, up to 10,000, so a plan that stops early reads little; a plan with none asks for 10,000 at once. Their rows are fetched 500 at a time. Between two fetches no query runs, so a plan refused or a stream ended commits and gives its connection back: none is closed, and no query is left behind. Postgres bounds each fetch with `statement_timeout`, not the whole query; the replica still gives the read up after 7 s and closes the connection then. What is read ahead of a plan is counted with its parent lists.

**Sessions.** A replica holds at most `database.max_connections` pooled sessions and four of its own. The operator's page says so.

## Amendment, 2027-01-01 (R4.02): all the work of a tree walk

Work that a walk did was not counted, one call of the walker could pass the limit several times over before it was checked, and nothing bounded how many walked at once (issue #814).

**The haves' trees read in looking ahead count, 256 entries as one.** Looking ahead reads the haves' trees beside each tree it goes into, and 900 trees of one file beside 16 haves of 900 entries made rounds of most of a second that counted as nothing. A tree's own entries count 16 as one there. The haves' cannot: an up-to-date client's haves are nearly the trees beside them and are read again in every round, and at 16 to one an honest fetch of 1,850 commits, 8 directories of 200 entries down, went from 94% of the limit to 119%. A round stops going into trees once it has read 1,048,576 of them, which is not before it has seen as far as ever where the haves are no wider than the trees beside them. Counted against the look-ahead's reach instead, up-to-date clients took about ten times the rounds and were refused.

**The walker stops at the limit,** not at the end of a round.

**Walks take places, a turn at a time.** What harms other callers is not how long one request goes on but how many cores the requests take at once. Fetch plans walk their trees on half the host's cores at most, at least one, and one token has half of those places at most, at least one. Those waiting are served in the order they came, so the places go round between tokens. A walk gives its place back after 1,048,576 of work and waits for one again. Without that, one step of a walk beside 16 haves of 4,000 entries took seconds, and a host with 2 or 3 cores, which has one place, kept every other plan waiting behind one stream of one token.

**A turn takes at most that, or one tree that takes more.** A walk does not start a tree that would take its turn past 1,048,576 unless it is the turn's first, since a turn that ended only after the tree that crossed it could take twice as much. The look-ahead reads the haves' trees the same way, and after more than 65,536 of walking it takes a turn of its own, unless the plan still holds its decoding part (below): that one turn can take the walk and then the look-ahead, which drops the trees the walk is done with before they are counted. So each time a small plan of another token waits for a place, it waits for at most about one turn for each other busy token, divided by the places.

**One tree is walked beside at most 32 MiB of haves.** The walker looks at what it has done between two trees and never splits one tree from its haves, so sixteen wide ones made one step of several turns: with 8 haves of 380,000 entries, another token's fetch of a tree 4 deep waited up to 3.4 s for the one place, against 12 ms on `main`. The haves' trees beside one tree are now used in the order the request gave them, up to the one that would take them past 32 MiB together. That is fewer than 1,048,576 entries, a turn, since an entry takes 35 bytes or more; a tree is at most 16 MiB, so the first is always used. The rest are left out beside that tree. A have only takes objects out of a plan, so leaving one out sends the same or more. The choice is made from the haves' rows, before a byte of them is read, and depends only on the request and what is stored, so a resumed plan is the same plan. A resume token made before this change, for a fetch where a have is now left out, can meet a changed plan: it is `INVALID_RESUME_TOKEN`, and the client asks for what it still lacks by id (0127 decision 8).

What an honest client pays, for one new commit beside the 16 before it in one directory, each commit changing one file of 4 KiB:

| Files in the directory | Before | Haves listed newest first | Haves listed oldest first |
| --- | --- | --- | --- |
| 50,000 (a tree of 2 MB) | 2 objects, 2,104,101 bytes | the same | 3 objects, 2,108,198 bytes |
| 207,000 (a tree of 8.7 MB) | 2 objects, 8,698,101 bytes | the same | 15 objects, 8,751,362 bytes |

So a client lists the haves nearest to what it wants first. Haves of narrower trees are all used, as before: 16 of them at each path an up-to-date client's fetch compares cost what they did.

**A round gives its decoding memory back before it waits for a place.** It holds its part from before it reads its trees until they are decoded, and what it decoded is counted as its stream's memory from then, where there is room for it. Where there is none, nothing is refused yet: the part stays for one turn of the walk, which drops what it walks, and what is left is counted then. Refusing on the count before the walk refused honest fetches for good, one new commit beside 16 haves in a directory of 207,000 files among them. Keeping the part for the whole walk was tried: a long walk then held up to 96 MiB for all of it. So a plan with no room, whose round takes more than a turn to walk and still has none after it, is refused, where a count after the whole round might have let it through. While a round kept its part until it was walked, 13 streams of one token, which walk one or two at a time, held all 128 MiB as they waited, and another token's round waited behind them. **One token's plans hold at most 96 of the 128 MiB** while they read, too. The share alone was tried first: two such tokens then held all of it while they waited, and a third token's plan of four levels took 5 to 9 seconds, against 2 before the places.

**The order.** A stream that waits for a shared place holds nothing that another token waits for, beyond its token's share of it. It takes a wide plan's place, then a database read, then its part of the decoding memory (its token's share, the wide plans' part, the replica's), then a place to walk in, whose holder waits for nothing. `streams.rs` lists them where they are defined.

**Measured** through a served store on a Mac, release build, with no CI job beside it. One token runs 16 streams, each asking for 5,984 trees of four files beside 16 haves of 500, 650 or 4,000 entries, their rounds just under 1 MiB of trees. The server has 4 threads and 2 places, as on a host of 4 cores, or 2 threads and 1 place. The host's cores were not restricted. The worst another token saw, over those three widths:

| Another token's call | 2 places | 1 place |
| --- | --- | --- |
| A fetch of 3 objects | 15 ms | 82 ms |
| `CheckObjects` of 3 ids | 7 ms | 7 ms |
| A fetch of a tree 4 levels deep | 18 ms | 200 ms |
| The same, beside one stream of haves of 4,000 | 21 ms | 160 ms |
| The same, beside two such tokens, haves of 650 | 200 ms | 466 ms |

`main` had no places. With the same threads its worst for the fetch of the tree was 252 ms beside one token and 2.0 s beside two. Where there is one place, the calls beside one token are slower here than there: 82 ms against 18 ms for the fetch of 3 objects, since it waits its turn. `main` also answered 9 to 18 times as many of the hostile requests of 500 and 650 entries in the same time, on as many cores as there were. That is the price of the places: one token's heavy fetches share its half of them.

**Wide haves**, measured the same way but with other work running, so roughly. Each hostile stream asks for 60 trees of one entry beside 8 haves of 380,000 entries. The worst another token's fetch of a tree 4 levels deep saw:

| Hostile streams | `main` | This change |
| --- | --- | --- |
| One, 1 place | 6 ms | 0.30 s |
| 16 of each of two tokens, 1 place | 24 ms | 1.3 s |
| 16 of each of two tokens, 2 places | 11 ms | 0.24 s |

`main` refuses every one of those streams, the single one at the walk limit and the others for their memory, so it has next to no walking to wait behind. It also refuses an honest client one new commit in a directory of 380,000 files beside the 16 commits before. Now that only two of the haves are used, the hostile streams fit and are answered, and they walk in the places. The honest client is answered too: 2 objects, or 16 with its haves listed oldest first. **What remains:** two members with directories of hundreds of thousands of entries, who mean harm, can make others on a store with one place wait for a second or more.

**What one request can still take.** The worst shape built for the walk itself, 900 trees of one file beside 16 haves of 900 entries above a chain of trees, is refused after about 4 minutes of one core, where by the count before it did not end.

**What lies between the trees is not counted.** A round's reads join objects under 64 KiB apart, and the walk counts the trees alone. So one request can make a replica read about 32 GiB from the bucket to get a few small trees: 4,096 rounds of 8 MiB. A token has one plan that reads so much at a time. This is a known limit. Counting those bytes, 256 as one, was tried and refused honest clones at half of the limit: trees that are read together are seldom neighbours, so a history whose commits each change several files has full rounds all through.

**Honest requests.** `store::fetch::walk_probe` states what each of the shapes an honest client asks for takes of the limit, and fails when one moves by more than half a point or passes it. The highest is at 98%. Where the haves are no wider than the trees beside them and none is left out, a walk takes the rounds it took before, and what is newly counted adds at most 4,096 to each, which costs 16,384 anyway: a request that took four fifths of the limit or less is not refused for that. The haves are also read in the request's order now and not by id, which changes what a walk drops for room and reads again: on the shapes of the table by 13 thousandths of the limit at most. A request nearer the limit, or with wider haves, can now be refused. An up-to-date client pays for its haves: at every path it compares, the store reads the whole of each have's tree it uses there, so 16 haves that differ by a file at each level cost 17 trees where one would do. That is left for a later change ([#820](https://github.com/reef-vcs/reef/issues/820)).
