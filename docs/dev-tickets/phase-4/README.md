# Phase 4 tickets

Source of truth for scope: [`docs/dev-phases.md`](../../dev-phases.md#phase-4-shared-lazy-object-store) (the Phase 4 table) and [`docs/design.md`](../../design.md) (Data model, Durability and backup, Open ecosystem), with [ADR 0011](../../adr/0011-hash-and-object-backend-by-phase.md) for the object format by phase. These files expand each Phase 4 row into an implementation brief. They are written for an implementing agent, not for humans: every decision that could be made in advance has been made here or in the ADR the brief implements, and the brief says which. If a brief and `dev-phases.md` disagree on scope, the brief wins for the implementation and the disagreement is fixed in `dev-phases.md` in the same PR. Where a brief departs from `dev-phases.md`, the departure is listed under "Departures from dev-phases.md" below, and `dev-phases.md` was edited to match when the brief was written. Briefs are added as each ticket starts, so the table below fills in with them.

R4.01 (store protocol) and R4.03 (Reef object backend) are the foundation: every other Phase 4 row builds on one of them. Their designs are [ADR 0127](../../adr/0127-store-protocol.md) and [ADR 0128](../../adr/0128-reef-object-backend.md), both accepted on 2026-12-25. The briefs implement those records decision by decision and add what the code needed that the records did not say.

R4.02 (store server) is the first row built on the foundation: the server for R4.01's protocol, over R4.03's object format. Its design is [ADR 0129](../../adr/0129-store-server.md), accepted on 2026-12-27, and its brief is [R4.02-store-server.md](R4.02-store-server.md).

R4.18 (store backup and restore) is designed in ADR 0129's decision 8 and its amendment of 2026-12-31, and its brief is [R4.18-store-backup-and-restore.md](R4.18-store-backup-and-restore.md). Its first pull request needs only the parts of R4.02 that are merged.

## What Phase 3 left behind and what every Phase 4 brief builds on

Phase 3 is complete and released as 0.5.0 (2026-12-23); main is 0.5.1 at `8d199b3b`, on jj-lib 0.47.0. Every Phase 4 brief builds on:

- **The v1 API** (`reef.api.v1`, [ADR 0029](../../adr/0029-daemon-api-v1.md)), at `API_REVISION` 78 (`crates/reef-api/src/lib.rs:49`): 31 files, every RPC classified `READ`, `WRITE` or `ADMIN` by `(reef.api.v1.access)`, a blake3 digest per revision in `API_DIGESTS`, `buf` lint (`STANDARD`, `COMMENTS`) and breaking checks (`FILE`) over the whole `crates/reef-api/proto` module, the review checklist, server streaming only, `ErrorDetail { kind, reason, chain, hint, next, metadata }` with UPPER_SNAKE reasons documented on each RPC. Every id in it is lowercase hex in a `string`; no message names a hash function. `reef_api::access` and `reef_api::methods()` mean "every v1 method", and the MCP tool table, `reef schema`, the remote rules table and the web listener's tests walk them. No server sets a message size, so tonic's 4 MiB decode limit applies (`tonic-0.14.9/src/codec/mod.rs:125`). The SDKs and the web UI generate from the protos at build time ([ADR 0054](../../adr/0054-sdks.md)); the TypeScript generators take the whole buf module as input.
- **Listeners**: the Unix socket, the loopback web listener with its pinned origin and WRITE allowlist ([ADR 0047](../../adr/0047-web-ui-transport-and-local-listener.md), [0094](../../adr/0094-the-pinned-web-origin.md)), and the remote listener ([ADR 0049](../../adr/0049-remote-listener.md)): one TLS port, rustls on ring, tokens `reef_<id>_<secret>` stored as `blake3(secret)` with scopes `read`, `write` and `device`, the gate that strips the header and puts the caller in the request (`crates/reef-daemon/src/remote/gate.rs:437-450`), ADMIN never remote, paired devices ([ADR 0095](../../adr/0095-paired-devices.md)). The threat model's [requirements for a listener that is not the socket](../../threat-model.md#requirements-for-a-listener-that-is-not-the-socket) hold for the store's listener too.
- **Evidence and identity**: DSSE envelopes over in-toto statements with SHA-256 ids, four predicate types (evidence, the two session-key types, provenance), verified by `reef-evidence`, which links no jj-lib, gRPC, tokio or SQLite so the store can read the format ([ADR 0055](../../adr/0055-evidence-object-format.md), [0057](../../adr/0057-operator-identities-and-session-keys.md), [0058](../../adr/0058-provenance-records.md), [0066](../../adr/0066-sigstore-keyless-session-keys.md)). Evidence names `{"gitTree": …}` and provenance `{"gitCommit": …}`, 40 or 64 hex (`crates/reef-evidence/src/statement.rs:36,256-262`, `provenance.rs:237-239`). A key is judged at the evidence row's `added_at`, and session keys live 1 hour by default, so evidence read on another machine hours later reads `EXPIRED` unless its first witness's time travels with it. Artifacts are SHA-256 addressed and per repository ([ADR 0056](../../adr/0056-evidence-artifact-store-and-retention.md)). The executor protocol is version 1 (`EXECUTOR_PROTOCOL`, [ADR 0059](../../adr/0059-executor-protocol.md)): executors pull jobs, and verify what they materialize against git SHA-1 ids, refusing anything but 40 hex (`crates/reef-executor/src/githash.rs:15,66-70`).
- **Landing**: the local landing service and its queue ([ADR 0064](../../adr/0064-landing-service-local.md)), batches and bisection ([0067](../../adr/0067-batching-and-bisect.md)), automatic landing ([0081](../../adr/0081-automatic-landing.md)), the landed history projection ([0075](../../adr/0075-landed-history-projection.md)) and its push to a git remote ([0077](../../adr/0077-pushing-landed-history.md)). Lifecycle transitions and landings are jj operations with `reef.lifecycle` and `reef.landing` attributes (`crates/reef-lib/src/jj/oplog.rs:300,303`) and rows in `reef.sqlite3`; lifecycle is "per daemon until a store reconciles" ([ADR 0063](../../adr/0063-change-lifecycle.md)). `LandChangeRequest` has no request id and `LandChange` no `idempotency_level`.
- **The daemon's database**: `reef.sqlite3`, schema 45 with migrations up to `0055_landing_destinations.sql`, numbered migrations never edited once merged, every row keyed by repository ([ADR 0003](../../adr/0003-sqlite-for-daemon-metadata.md)), copied whole by backups ([ADR 0020](../../adr/0020-local-backup-format.md)). The operation log is jj's, in the repository, and authoritative there. Repository ids are local to one daemon.
- **The git backend and its SHA-1 ids.** Objects are jj's git objects ([ADR 0011](../../adr/0011-hash-and-object-backend-by-phase.md)), so every tree, commit and file id Reef stores or signs is a git SHA-1. What [ADR 0128](../../adr/0128-reef-object-backend.md) found in the code, each checked at `8d199b3b`:
  - jj-lib 0.47's `Backend` (`jj-core-0.47.0/src/backend.rs:747-896`) has file, symlink, copy, tree and commit methods, `get_copy_records`, `gc` and `concurrency`, and no conflict method: a conflict is the commit's `root_tree: Merge<TreeId>` with labels, and `TreeValue` carries no file size. The default index takes its id widths from the store when it is built (`jj-default-index-0.47.0/src/store.rs:238-241`) and reads every commit each operation's view references (`:269-276`).
  - `GitBackend` keeps change ids in a side table, truncates the committer time to seconds and moves it back a second on an id collision (`jj-git-backend-0.47.0/src/git_backend.rs:1439-1468`). `SimpleBackend` hashes jj's `ContentHash` and its `gc` does nothing.
  - **Where Reef assumes git.** Reef passes `default_backend_factories()` everywhere (`crates/reef-lib/src/jj/repo.rs:479`, `restore.rs:118`, `push.rs:547`), requires a `.git` to register (`repo.rs:375-410`), and downcasts to `GitBackend` for GC, ignores, the tree-name check, push and fetch (`gc.rs:471,479`, `ignore.rs:57-77`, `tree_names.rs:81-90`, `push.rs`, `fetch.rs`). Its diff reads `get_copy_records` (`diff.rs:846`). Backups copy git-backend paths (`crates/reef-daemon/src/maintenance/backup.rs:581`). The base cache, the symbol store and the history index are keyed by git tree or blob ids.
  - Reef already rewrites the operation log: GC writes each kept operation again with mapped parents (`crates/reef-lib/src/jj/gc.rs:1109-1142`), rewrites the user's jj workspaces' `checkout` files (`:1072`), and the daemon maps the operation ids its rows hold through the old-to-new list (`crates/reef-daemon/src/maintenance/gc.rs:490-494`).
  - The daemon reopens a repository while the old `Repo` and its store are still alive in other threads (`crates/reef-daemon/src/repo/mod.rs:75`), so two backend instances on one store directory are normal.
  - No chunking code or dependency exists; `blake3` 1.8.7, `rusqlite` 0.41 and `sha1dc` are in the lockfile, and `zstd` is not.
- **The crate graph** (`crates/reef-testing/tests/crate_graph.rs`): `reef-lib` depends only on `reef-error`, `reef-api` on no Reef crate, `reef-testing` on no Reef crate, `reef-evidence` only on `reef-error`, nothing that links jj-lib is reachable from `reef`, and TLS is ring only. A new crate is added to its member list and its edges.
- **The trust model** ([`docs/threat-model.md`](../../threat-model.md), [ADR 0027](../../adr/0027-trust-boundaries-in-phase-1.md)): one uid is one trust domain; rows up to S-431. Phase 4 adds the first party that is not the operator's own machine: a store, and through it other daemons.

## Tickets

| ID | File | Size | Depends on | Unblocks |
| --- | --- | --- | --- | --- |
| R4.01 | [R4.01-store-protocol.md](R4.01-store-protocol.md) (three pull requests) | M | R2.01, R3.01, R3.03 | R4.02, R4.03 (its client and remote), and through them every other row |
| R4.02 | [R4.02-store-server.md](R4.02-store-server.md) (seven pull requests, the second in three) | L | R4.01; R4.03's PR 4 (`reef-objects`) | R4.07, R4.09, R4.18; R4.03's PR 10 waits for its PR 1 |
| R4.03 | [R4.03-reef-object-backend.md](R4.03-reef-object-backend.md) (PRs 4 to 12, PR 9 in seven) | L | R4.01, R0.04 | R4.04; R4.02 (through PR 4); the seams R4.11, R4.12 and R4.14 to R4.16 use |
| R4.04 | [R4.04-lazy-fetch-cache.md](R4.04-lazy-fetch-cache.md) (five PRs) | L | R4.03 | R4.05, R4.06, R4.08 |
| R4.05 | not yet briefed (Sparse profiles and prefetch hints) | M | R4.04 | none listed |
| R4.06 | not yet briefed (Lazy-fetch workspace backends) | L | R4.04, R1.11 | none listed |
| R4.07 | not yet briefed (Publish and fetch proposals with evidence) | M | R4.02, R3.09 | R4.08, R4.11 |
| R4.08 | not yet briefed (Private draft changes and ephemeral daemon mode) | L | R4.07, R1.16, R1.04 | none listed |
| R4.09 | not yet briefed (Store authentication and authorization) | M | R4.02, R3.03 | R4.10, R4.13 |
| R4.10 | not yet briefed (Store-issued session keys) | M | R4.09, R3.03 | none listed |
| R4.11 | not yet briefed (Landing service on the store) | L | R4.07, R3.14 | R4.12, R4.19 |
| R4.12 | not yet briefed (Federation) | L | R4.11 | R6.02 |
| R4.13 | not yet briefed (Hosted web UI) | M | R4.09, R3.33, R3.40 | none listed |
| R4.14 | not yet briefed (Harden git fetch and push, and work without a git program) | L | R3.17 | R4.16 |
| R4.15 | not yet briefed (Deterministic change IDs on import) | S | R1.25 | none listed |
| R4.16 | not yet briefed (Clean export of landed history) | L | R4.14, R3.16 | none listed |
| R4.17 | not yet briefed (Signing and release engineering) | M | R1.28, R2.05, R3.39 | R6.01 |
| R4.18 | [R4.18-store-backup-and-restore.md](R4.18-store-backup-and-restore.md) (five pull requests) | M | R4.02 | none listed |
| R4.19 | not yet briefed (Store load test) | M | R4.11, R2.22 | none listed |

## The order the foundation lands in

Twelve foundation pull requests, numbered as in the design record so the arena record and the briefs agree, and R4.02's seven (the second in three parts), which build on them; the crates and signatures they build are in the [sketch](sketch.md). R4.01 is PRs 1 to 3; R4.03 is PRs 4 to 12. R4.02's pull requests are numbered 1 to 7 in its own brief, and are written R4.02 PR 1 to R4.02 PR 7 here. Each ends green and is useful alone.

| PR | Ticket | What | Waits for |
| --- | --- | --- | --- |
| 1 | R4.01 | `reef.store.v1` schema, `STORE_REVISION` 1, `docs/store-protocol.md`; `reef.api.v1` revision 79 (`LandChangeRequest.request_id`, `Landing.receipt`, `ResetStorePosition`); `reef.sqlite3` migration `0056_store_remotes` in full | nothing |
| 4 | R4.03 | `reef-objects`: encodings, ids, the chunker and gear table, the pinned vectors, `git` ids; the executor's git hashing moves here | nothing |
| 2 | R4.01 | Witnesses: `reef_evidence::witness`, the daemon's witness at row add, judgement at witness time | 1 |
| 3 | R4.01 | `reef_api::store::auth`, `reef-store-testing`'s `MemoryStore` and conformance suite | 1, 2, 4 |
| 5 | R4.03 | `reef-pack`: packs and their locks, the index, `file_sizes`, recovery, GC, compaction, backup, `git_map` and `git_claims` | 4 |
| 6 | R4.03 | `ReefBackend`, local only; `store_factories` | 5 |
| 7 | R4.03 | The daemon on a Reef-backend repository; `Repository.backend` | 6 |
| 8 | R4.03 | `reefTree` and `reefCommit`, `evidence.digest`, executor protocol 2 | 1, 7 |
| 9 | R4.03 | Migration, in seven pull requests: the id registry (9a), executor file modes (9b), the op-heads fence (9c), old ids and the alias rule (9d), `reef repo migrate --check` (9e), the swap and undo (9f), `--finish` (9g) | 8; [the brief](R4.03-reef-object-backend.md#pr-9-migration-in-seven-pull-requests) orders them |
| R4.02 PR 1 | R4.02 | `reef-store-core`, with `MemoryStore` driving it; `MemoryStore`'s `unreferenced_object_quota`; the edit to R4.03's brief for PR 10 | 3, 4 (both merged) |
| 10 | R4.03 | `reef-sync`: the client, push, `check_position` | 3, 5, 7, R4.02 PR 1 |
| 11 | R4.03 | Clone, the follower, `StoreSource`, `reef repo store-reset` | 10 |
| 12 | R4.03 | `reef repo migrate --store`, `reef fsck`, the end-to-end test | 9, 11 |
| R4.02 PR 2a | R4.02 | `reef-store`, library only: the bucket client, the configuration it reads and the clocks; `scripts/store-services.sh` and the `store` CI job | R4.02 PR 1 |
| R4.02 PR 2b | R4.02 | Migration `0001_store.sql` whole, the signing key, the ownership fence and the ledger, `CreateRepository`'s rules in the core; `migrate`, `init` and `key` | R4.02 PR 2a |
| R4.02 PR 2c-1 | R4.02 | `serve` on a loopback address: tokens, TLS, the listener, the feed's notices and `RepositoryService` | R4.02 PR 2b |
| R4.02 PR 2c-2 | R4.02 | PROXY protocol, the listener's limits and backoff, and the ops port, which lift the loopback rule | R4.02 PR 2c-1 |
| R4.02 PR 3a | R4.02 | `CheckObjects` and `PutObjects`: segments, parts, completeness, usage counters and quotas | R4.02 PR 2c-2 |
| R4.02 PR 3b | R4.02 | `FetchObjects` and `FetchCommits`, their bounds and the receive buffer of accepted sockets | R4.02 PR 3a |
| R4.02 PR 4 | R4.02 | Refs, the log, the chained ledger, `restore-finish`, subscriptions | R4.02 PR 3b |
| R4.02 PR 5 | R4.02 | Attestations | R4.02 PR 4 |
| R4.02 PR 6 | R4.02 | Collection and retention; conformance 13 of 13; the differential test against `MemoryStore` | R4.02 PR 5 |
| R4.02 PR 7 | R4.02 | The image, the release and the reference deployment | R4.02 PR 6 |

So two chains run side by side: 4 → 5 → 6 → 7 → 8 → 9, and 1 → 2 → 3 → R4.02 PR 1 → 10 → 11, meeting at 12. R4.02 PR 1 also waits for PR 4, and PR 10 waits for it because the client's push in steps is tested against `MemoryStore`'s `unreferenced_object_quota`. R4.02 PR 2a to R4.02 PR 7 follow R4.02 PR 1 in a line, and no foundation PR waits for them. PR 3 waits for PR 4 because the reference server hashes and decodes every object it stores, which needs `reef-objects`. R4.02 changes no `reef.api.v1` message and no `reef.store.v1` message, field or RPC, so it takes no API revision and no store revision. PR 2c-1 adds one reason, `ROLE_REQUIRED`, which nothing sends until R4.09. API revisions are taken in merge order: PR 1 takes 79 and each later PR that changes `reef.api.v1` (7, 8, 9, 11, 12) takes the next.

## Departures from dev-phases.md

These were decided while writing the briefs (2026-12-24), from ADRs 0127 and 0128. `dev-phases.md` was edited to match in the same change, including R4.09's row below.

- **R4.01's store package only synchronizes; landing, lifecycle, jobs and artifacts stay in `reef.api.v1`, which gains two fields and one RPC.** "Protobuf services for objects, changes, evidence, subscriptions, and landing" is a new package, `reef.store.v1`, of 13 RPCs in five services (repositories, objects, refs, attestations, the store's log), with its own `STORE_REVISION`; changes and bookmarks move as refs, evidence, provenance and certificates as attestations with their signatures intact, and subscriptions over a linear store log (ADR 0127 decisions 1 to 13). Landing on a store is `reef.api.v1`'s `LandingService`, which a store serves; restating it in the store package would make two schemas for one call. `reef.api.v1` gains `LandChangeRequest.request_id`, `Landing.receipt` and `RepositoryService.ResetStorePosition` at API revision 79 (decisions 13 and 14). R4.01 also adds a fifth predicate type, `urn:reef-vcs:witness:v1`, so "when a trusted clock first saw it" crosses machines (decision 11, amending ADR 0055 and 0057), and so it builds on R3.01 and R3.03 as well as R2.01. "Documented" is `docs/store-protocol.md`, written for R6.02, and an in-memory reference server with a conformance suite that R6.04 grows (decision 16).
- **R4.03's repositories opt in by clone or migration, migration keeps the operation log, and evidence, provenance and jobs gain Reef digest keys.** "Repositories that opt in or that are created against a store" are `reef repo migrate` and `reef repo clone`, both ADMIN; nothing in `reef.toml` selects a backend (ADR 0128 decision 12). "Rewrites commit identities once and records the mapping": every commit the operation log reaches is converted and every operation rewritten, so undo and replay cross it; the mapping is the git commit's raw body in each converted commit (`git_origin`) and an index of pairings this machine checked (`git_map`), apart from unchecked claims (`git_claims`) (decisions 14 and 15). New evidence names `reefTree` and new provenance `reefCommit`, old evidence counts through a checked pairing, and a job on a Reef-backend repository needs executor protocol 2 (decision 16, amending ADR 0055, 0058 and 0059). Local backup copies the index and packs (decision 11, amending ADR 0020). A Reef-backend repository has no git object store: publishing, fetching from git and pushing landed history answer `NO_GIT_BACKEND` until R4.14 to R4.16 (decision 17). R4.03 ships the first fetch on a miss (`StoreSource`) and `reef fsck`.
- **R4.04 replaces the fetch policy behind R4.03's `ObjectSource`; commits are never lazy, and only objects the store holds are evicted.** *(The eviction rule and the access table are replaced: see the departures written with the R4.04 brief.)* "Fetches trees on demand and blobs on first read" already happens in R4.03, one `FetchObjects` per miss. R4.04 adds coalescing, tree closures on checkout, read-ahead, an access table and eviction, and keeps one rule: only a cache row with `on_store` set may be evicted. Commits are always fetched whole, because jj's index reads every commit a view reaches; shallow history is not supported (ADR 0128 decision 13). R4.04 also decides whether checking a git-id claim on a lazy clone, which can fetch one snapshot's files, needs consent or a bound (ADR 0128, open questions).
- **R4.11 serves `reef.api.v1`'s landing calls on the store and writes the landed commit with jj-lib over `ReefBackend`.** The calls it needs are listed in ADR 0127 decision 14, with the request id and the receipt R4.01 added; the receipt's predicate and which bookmarks are protected are R4.11's. Until R4.09 lets a repository pin a daemon's authority, the store's gate counts no daemon's witness, so evidence must reach the store within its session key's life or be produced on the store (decision 17).
- **R4.09 pins whose witnesses count.** A daemon counts only its own authority's witnesses until a repository can pin other authorities and stores; R4.09 adds that pinning, under ADR 0127 decision 11's rule, and decides who may add a witness to an attestation that already exists (0127, open questions).
- **R4.18's restore raises the store's epoch.** A daemon that sees a higher epoch, or a lower sequence in the same epoch, imports nothing and stops following that store until an operator runs `reef repo store-reset` (ADR 0127 decision 13). The store's signing key, which R4.18 already backs up for landing receipts, also signs witnesses (decision 11).

These were decided while writing the R4.02 brief (2026-12-27), from ADR 0129, accepted on 2026-12-27. `dev-phases.md`'s R4.02 and R4.18 rows were edited to match in the same change.

- **R4.02 builds the server on a protocol core shared with `MemoryStore`, and keeps no state outside Postgres and one bucket.** "Rust service, Postgres metadata, S3-compatible blob storage" is a stateless `reef-store` binary over a new publishable crate, `reef-store-core`, which holds every storage-free rule of the protocol and which `MemoryStore` drives too; a differential test compares the two (ADR 0129 decision 1). Postgres holds every row, and the bucket holds verified object encodings in segments, a ledger of every position the store has shown, and an ownership fence (decisions 4, 5 and 8). The store's epoch becomes per repository, and a store-wide raise happens at `restore-finish --takeover`; this amends ADR 0127 decision 13 (see "Amended records"). "Health and readiness endpoints and operational metrics in Prometheus format" are on a loopback ops port outside the auth layer, and "Docker image" is a distroless image of the release's musl binary (decisions 14 and 16). R4.02 also issues the store's tokens and seals its signing key, which R4.09 and R4.11 build on (decisions 11 and 12).
- **R4.18 inherits four restore rules from R4.02.** It never rolls back the bucket's `meta/`, `l/` or `trash/` keys; restores Postgres only to a point within the retention window, less `gc.skew_margin`, when `restore-finish` runs; ends every restore with `restore-finish --takeover`, which raises the epochs unless `--same-history` proves nothing shown was lost; and, when both layers are restored, puts the bucket's restore point at or after the database's and before the database's plus the window (ADR 0129 decision 8). design.md's "an object storage backup taken before the database backup" holds only for a bucket kept live; R4.02's PR 2c corrects `docs/design.md`.
- **R4.18 leaves the bucket alone** (2026-12-31, ADR 0129's amendment). This replaces three of the four rules above: the database alone is put back, a restore is proven by finding every segment it names, and nothing is deleted for a window after it. `dev-phases.md`'s R4.18 row and `docs/design.md` were edited to match.

These were decided while writing the R4.04 brief (2026-12-30). `dev-phases.md`'s R4.04, R4.06 and R4.08 rows were edited to match in the same change.

- **R4.04 removes whole downloaded packs on the store's word, and does not promise "only the touched files".** A workspace stays a full checkout until R4.06, which is what meets the phase's "fetching only touched files". What may be removed is decided by where it is stored and by `ConfirmObjects`, a new call that says the store will keep an object, not by the `on_store` mark; there is no access table ([R4.04's brief](R4.04-lazy-fetch-cache.md), amending ADR 0127, 0128 and 0129). `reef.store.v1` moves to revision 3, the one change to it since R4.02's brief.

## Seams later rows inherit

Not scope changes, but fixed by the foundation, so each later brief starts from them: R4.02 implements five services and chooses nothing about the wire (ADR 0127, Consequences), though ADR 0129 changes what the epoch, operation ids and two refusals' metadata mean; R4.08's ephemeral journal starts from opaque per-daemon operation blobs that the restoring client verifies itself (0127 decision 17); R4.09 replaces `ScopeAuthorizer` behind `reef_api::store::auth` and decides who may add a witness later; R4.12 is a store acting as a client of another with the same RPCs; R4.14's import is the migrator's converter fed by gitoxide, R4.15 fixes the rule for an imported commit's change id ([ADR 0130](../../adr/0130-change-ids-on-git-import.md)), and R4.16 exports `git_origin` verbatim only for a pairing in `git_map` (0128 decision 17). Each ADR's "Open questions" names the ticket that owns it.

Requirements the foundation's reviews set for rows not yet briefed, which each brief takes up:

- **R4.04 and R4.08: a mark is not permission to remove.** `on_store` says the store held the object and its closure when it was marked. A store that un-anchors (R4.08) can collect it later, and a forced push or a rewrite leaves the old commit's marks set. So nothing is removed on a mark alone: R4.04 removes only what `ConfirmObjects` answers `ANCHORED` ([its brief](R4.04-lazy-fetch-cache.md)).
- **R4.07: a divergent change cannot be pushed** (ADR 0127 decision 9). R4.03's push moves a change ref to any commit of the change, so both sides of a divergent change can be pushed one after the other without `force`; R4.07, the first caller, refuses a divergent change before it pushes.

## Amended records

ADR 0127 and ADR 0128 amend thirteen accepted records, 0055 by both. Each amended record names its amendment in an `Amended by` line in its header and in the [ADR index](../../adr/README.md), as for 0029 and 0090:

| ADR | Amended by | What |
| --- | --- | --- |
| [0003](../../adr/0003-sqlite-for-daemon-metadata.md) | 0128 | a second SQLite file, the object index, inside the repository |
| [0011](../../adr/0011-hash-and-object-backend-by-phase.md) | 0128 | fills in phase four |
| [0020](../../adr/0020-local-backup-format.md) | 0128 | what a backup copies for a Reef-backend repository |
| [0024](../../adr/0024-repository-onboarding.md) | 0128 | a repository may be created with no git repository |
| [0029](../../adr/0029-daemon-api-v1.md) | 0127 | a second package with its own revision; `bytes` ids in one service; `request_id` and `receipt` |
| [0036](../../adr/0036-operation-log-subscriptions.md) | 0127 | on a store a position is a sequence |
| [0038](../../adr/0038-subscription-broker.md) | 0127 | on a store a position is a sequence |
| [0055](../../adr/0055-evidence-object-format.md) | 0127, 0128 | the witness predicate; the `reefTree` key |
| [0057](../../adr/0057-operator-identities-and-session-keys.md) | 0127 | the authority key signs witnesses; a row is judged at its witness time |
| [0058](../../adr/0058-provenance-records.md) | 0128 | the `reefCommit` key |
| [0059](../../adr/0059-executor-protocol.md) | 0128 | executor protocol 2 |
| [0063](../../adr/0063-change-lifecycle.md) | 0127 | the store's record wins for a change with a ref on it |
| [0064](../../adr/0064-landing-service-local.md) | 0127 | a landing request is deduplicated by its request id |

### Records ADR 0129 amends

ADR 0129 was accepted on 2026-12-27. It amends four accepted records, each of which names it in an `Amended by` line in its header and in the [ADR index](../../adr/README.md):

| ADR | Amended by | What |
| --- | --- | --- |
| [0009](../../adr/0009-error-and-logging-conventions.md) | 0129 | the store binary installs its own subscriber over `reef_client::logging::stderr_layer`, with field names from `reef_store::telemetry::fields`, because it links neither `reef-lib` nor `reef-daemon` |
| [0049](../../adr/0049-remote-listener.md) | 0129 | for the store's listener only: 256 handshakes at once (decision 3); a revoked token's streams end with the revocation's notice, or within 30 s, about 53 s after a failover that leaves the old primary up with no new connection possible (decision 5); the 16-stream cap per token counts fetch streams only (decision 8); 4,096 connections per replica and 256 per address, counted after PROXY protocol, and no backoff for an address that showed a live token within 10 minutes (decision 11) |
| [0056](../../adr/0056-evidence-artifact-store-and-retention.md) | 0129 | decision 2's "R4.02's blob storage" is the store's bucket, with the prefix `r/<repo>/a/` reserved for R4.07's `ArtifactBytes` |
| [0127](../../adr/0127-store-protocol.md) | 0129 | decision 13: the epoch a response, frame or `Repository` carries is its repository's, `reef-store repo-reset` raises one repository's epoch, `GetStoreInfo` reports the store's floor, and a store-wide raise happens at `restore-finish --takeover`; decision 15: the subscription limit is per serving process, `TOO_MANY_SUBSCRIPTIONS` gains `bound` metadata and `UNAVAILABLE` gains `cause`; decision 10: an operation id is the hex of the log's hash chain at that operation |
