# Reef: Agent-Native Version Control

*Design document. Last updated 2026-10-15.*

Architecture decisions are recorded in [docs/adr](adr/README.md).

## Summary

Reef is a proposed open source version control system built for a world where AI agents author most code. The name is the metaphor: a durable structure built by countless small organisms. It keeps git's content-addressed Merkle storage but replaces git's working model with one suited to many concurrent, speculative, token-constrained authors: the working copy is always a snapshot, changes have stable identities that survive rewrites, conflicts are storable objects rather than blocking states, every operation is undoable, and each change carries signed evidence of the tests and builds run against it.

The most immediate pain it removes is git worktrees. Agents need isolated working directories, but worktrees are full copies with no owner and no expiry, and their dependency directories dwarf the source. We replace them with leased, copy-on-write workspaces that cost only what the agent changed and reclaim themselves when the agent goes away.

The system is a protocol and a daemon, not a hosted service. It works fully local, federates between self-hosted stores, and round-trips to git so one person on a team can adopt it against an ordinary GitHub repository. We recommend building on Jujutsu's data model and Rust crates rather than starting clean. The project lives at [github.com/reef-vcs](https://github.com/reef-vcs).

## Problem

Git was designed for a few dozen humans making a few commits a day. Agents break every assumption behind that design.

- **Commit volume rises by orders of magnitude.** Thousands of small changes a day from dozens of concurrent writers on the same repository. Any operation that costs O(repository size) becomes the bottleneck.
- **Most work is speculative.** An agent tries several approaches and keeps one. Branching, snapshotting, and discarding must be nearly free, and discarded work must clean itself up.
- **The consumer of history is also an agent.** Tokens are a performance metric. A unified diff that costs 40k tokens to read is slow regardless of how fast it computed.
- **Conflicts are routine.** Two agents editing the same file at once is the normal case, not the exception. A conflict that halts the agent in a modal state halts the fleet.
- **Trust shifts from author to evidence.** No human can review every line of agent output. A change must carry verifiable evidence: which tests ran on exactly this tree, what the build produced, which task and instruction caused it.
- **Git ceremony is pure waste.** Staging areas, detached HEADs, interactive rebase, and parsing porcelain output burn tokens and cause errors. Agents want a typed API, not a shell dialect.

### Worktrees in particular

Git worktrees are the current answer to agent isolation, and they fail in five ways.

1. **Every worktree is a full materialized copy.** Twenty agents means twenty copies of the tree. Git shares nothing below the object store.
2. **The source tree is not the big part.** Each worktree gets its own node_modules, virtualenv, target directory, and build cache. These are often ten times the checkout and git knows nothing about them.
3. **Worktrees have no owner and no expiry.** An agent crashes and its directory, branch, and metadata persist forever. Pruning is manual and only works after the directory is already deleted.
4. **A worktree is bound to a branch.** Two agents cannot sit on the same branch, so agents invent throwaway branch names, which is where branch sprawl comes from.
5. **Worktrees hold the only copy of uncommitted work.** Deleting one to tidy up risks losing something, so nobody deletes anything.

## Goals and non-goals

**Goals**

- Operations cost O(what changed), never O(repository size). Status, snapshot, and diff are instant on a monorepo.
- Hundreds of concurrent agents on one repository with no locks and no coordination between them.
- Workspaces cost disk proportional to the agent's edits and reclaim themselves automatically.
- Conflicts never block. They are stored, delegated, and resolved asynchronously.
- Every mutation is undoable from a single operation log.
- Changes carry signed, verifiable evidence of tests and builds.
- A typed local API with structured output. Agents never parse text.
- Token-efficient views of state and history, including symbol-level diffs.
- State changes are observable in real time by subscription, by humans and agents alike. Nothing polls.
- Fully local operation with no server, plus federation between self-hosted stores.
- Lossless enough git interop that one developer can adopt it on an existing GitHub project.

**Non-goals**

- Replacing GitHub or any code review platform. Humans keep reviewing where they review today.
- Running builds or tests. The system defines the attestation format and the executor is external.
- A hosted service. The reference implementation is a daemon and a protocol anyone can run.
- Structural merge for every language at launch. We start with the languages agents write most and fall back cleanly.
- Running agents. Reef never starts an agent or holds the prompt that started one. Agent runtimes integrate through the API and the MCP server, whether they run on a laptop or in the cloud, and Reef is where their work is seen, steered, and approved.

## Design principles

1. **Snapshots, not commits.** The working copy is always a snapshot. There is no staging area and no uncommitted state. Jujutsu has proven this model and agents work well with it.
2. **Stable identity, mutable content.** A change has a permanent ID that survives rebase and amendment. The content hash is secondary. Agents reference the change ID across sessions without caring that it was rewritten.
3. **Conflicts are first-class objects.** A merge that conflicts still produces a valid snapshot containing the conflict. It can be stored, pushed, handed to a resolver agent, or fixed later. Nothing blocks.
4. **Everything is undoable.** A global operation log records every mutation of repository state, so any agent action reverts in one call. This is the safety net that makes autonomous operation acceptable.
5. **Workspaces are caches, not truth.** Working directories are leased, copy-on-write, and reclaimable. The store always holds the latest snapshot, so deleting a workspace loses nothing.
6. **Hub and ephemeral workspaces, not full distribution.** One authoritative content-addressed store per repository with lazy-fetching clients. Full clones are the exception. Piper and Sapling converged here for the same reasons.
7. **Evidence rides with the change.** Test results, build hashes, and provenance are content-addressed objects linked to the snapshot they were computed against. Landing is gated on evidence, not on who pushed.
8. **API first, CLI second.** A local daemon speaks a typed protocol. The CLI and an MCP server are thin clients. No agent should ever regex a log.

## Data model

Five object kinds, all content-addressed and stored in one Merkle structure. Through phase three the objects live in Jujutsu's git backend, so tree, blob, and snapshot identities are git SHA-1 hashes; Reef's own backend with BLAKE3 identities and chunked blobs arrives with the shared store in phase four, and change IDs are unaffected by the switch. A new change's ID is random; a git commit imported for the first time keeps the one its header names or gets one derived from its commit ID ([ADR 0130](adr/0130-change-ids-on-git-import.md)).

| Object | Identity | Holds | Mutable |
| --- | --- | --- | --- |
| Tree | Content hash | Directory entries with per-entry hashes and modes. Unchanged subtrees share hashes across snapshots. | No |
| Blob | Content hash | File content. Large files split by content-defined chunking so near-duplicates share chunks. | No |
| Snapshot | Content hash | A tree hash, parent snapshot hashes, author, timestamp, and the change ID it belongs to. May contain conflict markers as structured data. | No |
| Change | Stable random ID | A logical unit of work. Points at its current snapshot. Survives rebase, amend, and squash. The thing agents and humans name. Carries dependency edges on other changes, so a stack of changes is explicit. | Yes, pointer only |
| Evidence | Content hash | A signed attestation: the tree hash of the snapshot it was computed on, the key that signed it (an attestor, once an identity is bound to the key), the kind (test, build, lint, policy), result, and an optional artifact hash. Artifacts live in a separate store with its own retention policy, since evidence volume outgrows code volume at agent scale. | No |

**Operation log.** Every mutation of repository state, including snapshot creation, change rewrites, workspace leases, and landings, appends an operation that records the previous and next state of all affected references. The log is itself content-addressed and forms a chain. Undo is a pointer move, scoped to the operations an agent performed on its own changes. Undoing an operation that another change has built on does not rewrite that change silently; it marks the dependent with a conflict object for its owner to resolve. Concurrent operations from different agents merge as a DAG, so no agent ever waits on another to record its work.

**Conflicts.** A conflicted snapshot stores each hunk as a structured record: the base, each side, and the commit each side came from (jj stores the sides; Reef computes the hunks and attributes each side when read, [docs/conflicts.md](conflicts.md)). The working copy renders this as markers for tools that need text, but the API exposes it as data. A conflicted snapshot is a legal parent, can be pushed, and can be assigned to another change for resolution. Conflicts also carry backpressure: landing refuses a conflicted change, a conflict whose owner's session has ended moves to a resolver queue with a priority ([docs/conflicts.md](conflicts.md#who-resolves-a-conflict)), and a change cannot acquire a second unresolved conflict ancestor without policy approval.

**Stacks.** A change may depend on other changes. The dependency edge is explicit on the change object: its commit's parents, which jj keeps through every rewrite ([ADR 0078](adr/0078-stacks.md)), so a task decomposed into several changes lands as an ordered stack, and landing can accept a prefix of the stack when a later change fails its gate. A dependent can be proposed on its own while its dependency is still proposed; it is a separate proposal linked to the dependency, with its own evidence and review, and the landing queue orders the two by the edge. Amending a change rebases its dependents onto the new snapshot and keeps their IDs, and a dependent that no longer applies cleanly carries a conflict object rather than blocking the amend. When a dependency is declined or withdrawn, each dependent returns to its owner with a conflict object naming the missing dependency, or to the resolver queue if the owner's session has ended. When a dependency is superseded, its dependents are rebased onto the superseding change.

**Proposals.** A proposal is a change or stack put forward for main with its evidence. It is not a separate object; it is the change in its proposed state. A change moves through draft, proposed, queued, landed, and one of declined, withdrawn, or superseded, and the operation log records each transition. The change ID identifies the proposal, so there is no second number to track. R3.09 records each transition as an operation and a row that outlives GC ([ADR 0063](adr/0063-change-lifecycle.md), [proposals](proposals.md)).

**Provenance.** Each snapshot carries a provenance record: agent identity, model and version, session ID, originating task reference, a hash of the instruction that produced the change, and a signature over all of it. The record is kept beside the snapshot, keyed by its commit and found by its change, never written into it, so git export does not carry it. This is what makes a thousand agent commits auditable after the fact.

**Published versus working history.** The operation log keeps every agent step. Landed history is a curated projection that policy produces at landing time, so squashing is a rule rather than a chore and humans read a legible history without agents losing their undo trail. The projection keeps one commit per change, its description summarized with trailers when the destination's policy asks for it ([docs/landing.md](landing.md#what-lands-on-the-destination), [ADR 0075](adr/0075-landed-history-projection.md)).

## Workspaces

A workspace is a materialized directory an agent can run tools in. It is a cache of a snapshot, never the source of truth, and it is designed so that orphaned workspaces cannot exist.

**Always snapshotted.** The daemon snapshots the working copy on every API call and on a short timer, driven by filesystem notifications. Dirty state always exists in the store within seconds of being written. Deleting a workspace therefore loses nothing, which is what makes automatic cleanup safe. These snapshots stay on the machine. Only a change that an agent or human explicitly publishes leaves it, so half-written edits never reach a shared store. The one exception is a daemon running in ephemeral mode on a disposable machine, which streams its snapshots to the store as private drafts; see Deployment topologies.

**Leased.** Every workspace records an owner, the change it is working on, a purpose string, and a lease that the agent's session must heartbeat. When the lease lapses, the daemon takes a final snapshot, records it in the operation log, and reclaims the directory. An agent that crashes leaves a snapshot and a log entry, not a directory.

**Copy-on-write materialization.** Creation shares every unchanged byte with the store.

| Platform | Mechanism | Cost to create | Disk per workspace |
| --- | --- | --- | --- |
| Linux | overlayfs: read-only snapshot as lower layer, thin writable upper layer | Mount, milliseconds | Modified files only |
| macOS | APFS file clones over a materialized snapshot | Metadata per file, no data copied | Modified files only |
| Linux with btrfs or XFS | Reflink copy | Metadata per file | Modified files only |
| Sandboxed microVM (Firecracker, gVisor) | Snapshot served from the daemon over virtiofs or NFS; the guest writes to its own upper layer and the daemon still owns the lease | Mount, milliseconds | Modified files only, held by the daemon |
| Fallback | FUSE or NFS loopback mount with lazy fetch on first read | Immediate | Files read plus files modified |

**Dependencies and build state live outside the tree.** The workspace spec declares shared stores to mount or link in: a content-addressed package store in the style of pnpm or Nix, and a build cache keyed by tree hash. Twenty workspaces on the same lockfile share one copy of the dependencies. Shared stores are verified against the lockfile hash and written only by the daemon and, on Linux when the daemon has `CAP_SYS_ADMIN`, mounted read-only; elsewhere they are protected by file modes, which a process running as the same user can undo ([threat model](threat-model.md)). Build outputs never enter a snapshot. An agent that changes one file inherits cached results for everything else.

**Many tasks need no workspace.** Review, search, analysis, and small edits run against the store through a virtual API: read a file at a snapshot, apply an edit, receive a new snapshot hash. A directory is materialized only when something must execute, such as a build or test run. Most of an agent fleet never touches the filesystem, which cuts workspace count more than any storage trick.

**Decoupled from branches.** A workspace points at a change ID. Several workspaces can sit on the same change, and a workspace can move between changes without being destroyed and recreated.

**Inventory owned by the daemon.** Listing workspaces shows owner, lease state, change, dirtiness, and measured disk usage from one source. Garbage collection reclaims snapshots unreferenced by any named change and older than the undo window, and reports what it reclaimed.

Jujutsu covers roughly a third of this today. It snapshots automatically and supports multiple workspaces, so stale work is never lost. It does not do copy-on-write materialization, leases, shared dependency stores, or the virtual workspace API, and each of its workspaces still costs a full checkout.

## Architecture

```mermaid
flowchart TB
    subgraph clients [Clients]
        CLI[CLI]
        MCP[MCP server]
        SDK[SDK over typed API]
    end

    subgraph daemon [Local daemon]
        SNAP[Snapshot engine<br/>watcher-driven, hashes only changes]
        WS[Workspace manager<br/>leases, CoW mounts, auto-reclaim]
        MERGE[Merge engine<br/>commutation, AST, text fallback]
        QUERY[Query layer<br/>symbol-level diffs, history as a database]
    end

    STORE[(Local object store<br/>Merkle trees, operation log, chunked blobs)]
    EXEC[Trusted executor<br/>builds and tests a tree hash, signs results]
    REMOTE[Remote store and landing service<br/>self-hosted or federated; checks evidence and policy, lands]
    GIT[Git remote<br/>lossless export and import]

    CLI --> daemon
    MCP --> daemon
    SDK --> daemon
    daemon --> STORE
    daemon -- materialize, run --> EXEC
    EXEC -- signed evidence --> STORE
    STORE <-- lazy fetch down, changes and evidence up --> REMOTE
    REMOTE <-- round-trip --> GIT
```

Agents talk only to the local daemon. The daemon owns snapshots, workspaces, merging, and queries, and syncs lazily with a remote store that gates landing on signed evidence from a trusted executor. One daemon runs per machine and serves every repository registered with it; all of its state is keyed by repository, and it keeps its own configuration and state directory rather than reading Jujutsu's user configuration.

### Storage

A Merkle tree of directories and files hashed with BLAKE3, which parallelizes across cores, in Reef's own backend from phase four; until then the objects are jj's git objects with SHA-1 identities, as the data model section states. Per-directory hashes make comparing two snapshots of a monorepo O(changed subtrees). Large files use content-defined chunking so near-duplicate blobs across speculative branches share storage. The local store is a cache in front of the remote store: a new workspace pulls metadata and fetches file content on first read. Language servers and build tools walk whole trees and would defeat lazy fetch, so a repository can declare sparse profiles and prefetch hints that materialize the subtrees a task will touch.

Status is answered from an incrementally maintained index fed by filesystem notifications, never from a tree walk. The index is jj's working-copy state, a file per workspace under the daemon's state directory that records each file's size, mtime, type and content hash, plus an in-memory journal of the paths the watcher reported since the last scan, synced to each read ([ADR 0048](adr/0048-status-from-the-watchers-journal.md)). It stays consistent across concurrent agents because one daemon is its only writer and no two agents share a workspace. It is marked stale after a watcher overflow, a restart or a failed snapshot, and a full walk rebuilds it; the walk is the fallback, not the path.

### Merge engine

Three tiers, tried in order.

1. **Patch commutation.** If two changes touch disjoint regions, they merge without inspection. This covers most agent concurrency because agents on different tasks rarely edit the same lines.
2. **Structural merge.** For supported languages, tree-sitter parses both sides and merges at the syntax level, so two agents adding different functions to the same file merge cleanly even when their insertions overlap textually.
3. **Line-based fallback.** A standard three-way merge that produces a first-class conflict object rather than failing.

Formatting runs before hashing in repositories that opt in, so whitespace churn never reaches the merge engine.

Generated files get their own driver class. Lockfiles such as package-lock.json, Cargo.lock, and go.sum are where parallel agents collide most often, and no text or syntax merge helps. The driver merges the manifests and regenerates the lockfile from the result, and the same class covers other derived files a repository declares.

### Landing

An agent proposes a change plus evidence, or a stack of dependent changes as one proposal. The landing service verifies that each evidence object's snapshot hash matches the submitted tree and that the attestor is trusted by [repository policy](policy.md). It applies policy rules such as required test kinds, maximum diff size, forbidden paths, and human sign-off for designated areas. It refuses a change that still contains a conflict.

Landing then rebases onto the current head. A rebase produces a new tree hash, so evidence computed on the submitted tree proves nothing about the rebased one, and disjoint hunks are no guarantee of semantic compatibility: one agent can change a signature while another adds a caller. The landing service is therefore a merge queue. It batches rebased changes, asks the trusted executor to run the required checks on the batch head, lands the batch if the checks pass, and bisects the batch to find the culprit if they fail. A stack lands as a prefix: if a later change fails, the earlier ones still land. Policy can declare an evidence transfer rule for cheap checks such as lint, accepting results from the submitted tree when the hunks commute, so only expensive checks rerun on the batch.

If the rebase does not commute, the proposal returns to its owner with a conflict object, or to the resolver queue if the owner's session has ended. This is a merge queue inside the version control system rather than one bolted onto CI. R3.13 builds its local form, landing on request ([ADR 0064](adr/0064-landing-service-local.md), [landing](landing.md)), and R3.14 its batches, the checks on the batch's tree and bisection ([ADR 0067](adr/0067-batching-and-bisect.md)), and R3.15 its evidence transfer rules ([ADR 0099](adr/0099-evidence-transfer-rules.md)), and R3.48 the rules for evidence and sign-offs across a change's own edits ([ADR 0106](adr/0106-evidence-across-edits.md)).

### What evidence proves

Evidence is a verifiable claim, not a formal proof. A proof in Reef is a chain of five links, and the landing gate checks each one: a claim bound to an exact tree hash (and, for a person's sign-off, to the diff of the commit it was given on); an attestation signing that claim in a standard envelope; an attestor that repository policy trusts, which excludes the submitting agent signing its own test run; policy satisfaction, where the required evidence kinds for the touched paths are all present; and coverage, where the symbol-level diff and per-target evidence show which changed symbols the checks exercised. The proposal view renders this chain, and the reviewer's question becomes whether the chain is good enough for this change rather than what the lines do.

Two gaps remain and are stated rather than hidden. Tests prove the code does what the tests check, not that it does what was intended. Reef puts intent first in the proposal view so the reviewer judges whether the evidence bears on it, which is a smaller judgment than reading the diff but still a human one. And an agent that writes both the code and its tests produces circular evidence. Three mitigations, all expressible in policy, close most of that gap. Test changes are shown as their own thing in the proposal view, so a deleted assertion is as visible as a new function. A behavioral diff evidence kind has the executor run the suite on the base tree and on the proposal and attest to what changed in outcomes: newly passing, newly failing, added, and removed tests, so a change that goes green by removing tests shows as removed tests (R3.22, [ADR 0105](adr/0105-behavioral-diff-evidence.md)). And for designated paths, policy can require tests to come from a different change than the code, or require human sign-off on test changes even when code changes need none.

### CI load

Agents overrun conventional CI because every push triggers a full pipeline and nothing deduplicates or batches. Reef removes most of that load structurally. Local snapshots never trigger anything; only proposals are tested. The landing queue tests a batch head rather than each proposal. Evidence is keyed by tree hash, so an identical tree is never tested twice. Evidence transfer rules skip cheap checks after a commuting rebase, and build caches keyed by tree hash make the remaining runs incremental.

The landing gate goes further by requesting the minimum set of checks that satisfies policy. It knows the symbol-level diff, the evidence already cached for ancestors and siblings, and the check kinds policy requires, so it asks the executor for only the targets the change can affect (R3.18: [ADR 0111](adr/0111-minimal-check-set.md), [policy](policy.md#unaffected-targets)). Evidence kinds are fine-grained enough that a passing test target on a tree is one object, so partial results compose instead of forcing full reruns (R3.19: a policy's `[targets]` table, `ADR 0102`). Policy sets compute budgets per proposal, per agent, and per repository, and a proposal that exhausts its budget surfaces in the triage inbox rather than running up a bill. R3.20 builds them ([ADR 0103](adr/0103-compute-budgets.md), [landing](landing.md#compute-budgets)). Proposals a human is waiting on are scheduled before proposals an agent is waiting on.

Running the jobs stays outside Reef. Sandboxing, hermetic builds, remote execution, and runner fleets are an established domain, and Reef sits on top of it through the evidence format and the executor protocol. Scheduling is Reef's, execution is the executor's, and the protocol between them is what Reef must get right: a request names a tree hash, the targets to check, the evidence kinds expected, and a budget; a response is signed evidence plus artifacts; progress streams over the presence channel. The protocol is written down before the reference executor is built, so other executors can be built against it.

### Query layer

History is a database. Agents ask structured questions such as which changes touched a given symbol in the last week and what their test outcomes were, and receive structured rows. Diffs are available at the symbol level as well as the line level, which is both more useful to an agent and far cheaper in tokens than a unified diff.

### Provenance

Each snapshot carries the agent identity, model, session, originating task, and a hash of the instruction that produced it, signed by a short-lived session key (R3.04: one record per commit the daemon records for a workspace, signed by a key the daemon holds in memory for the workspace's session; the model, task and instruction hash are declared by the client and never verified, and the instruction's text never reaches Reef). The daemon, or the store for a human acting from a device with no daemon, issues session keys bound to a longer-lived operator or CI identity in the keyless Sigstore pattern (R3.03: the daemon's authority key certifies them; R3.42: Sigstore's Fulcio certifies keyless ones against a CI job's or a person's OIDC identity, [ADR 0066](adr/0066-sigstore-keyless-session-keys.md)), so provenance chains to a person or pipeline without long-lived agent secrets, and a session key can be revoked without touching anything else. Policy can require provenance for landing, and the query layer can filter and aggregate on it.

### API

The daemon exposes a typed protocol over a local socket with structured responses, and optionally over TLS with token authentication so a daemon on a remote machine can be reached by the same clients. The CLI and the MCP server are thin clients of the same API, so an agent and a human see identical state. Every call is idempotent where possible and returns the operation log entry it created, so a client can undo exactly what it did.

**Subscriptions.** The operation log is the event stream. The daemon and the store expose a streaming subscription filtered by repository, change, workspace, or agent, and clients render deltas rather than polling. Presence is a second, ephemeral channel over the same connection: an agent running tests, an agent editing in a directory, a lease heartbeat, a batch's progress through its checks. Presence is never persisted, so the log stays an audit trail and liveness stays cheap. Agents use both channels the same way humans do, waiting for a proposal to land or for a reviewer's instruction instead of polling. Because the log is complete, any live view can be replayed from any point in time.

### Durability and backup

Reef holds state in four places, and only two of them need protecting.

| State | Where | Authoritative | Rebuilt from |
| --- | --- | --- | --- |
| Objects, snapshots, changes, operation log | The jj repository on the local machine, or the store | Yes | Nothing. This is the history. |
| Reef metadata: workspace records, leases, evidence index, provenance | SQLite in the daemon state directory, every row keyed by repository, or Postgres on the store | Yes, except leases; evidence and provenance within their retention | Leases expire and are reissued |
| Evidence artifacts: logs and build outputs | The artifact store, with its own retention | Yes, within retention | Re-running the executor |
| Workspaces, base caches, status index, symbol index | Local disk | No | The store, by materialization or re-indexing |

Workspaces are caches by design, so losing a machine's working directories loses nothing that was snapshotted.

**Local backup.** The daemon exposes a backup operation that produces a consistent copy of a repository's authoritative state without stopping agents for long. It holds the write lock briefly, copies SQLite through its online backup API, copies the object and operation files, which are immutable and content-addressed and so can be copied without a lock, and copies the operation heads last, so the backup never references an operation it does not contain. Restore points a daemon at the copy: workspace records are kept, their directories are rematerialized on demand, and leases are treated as expired with a grace period, so nothing is reclaimed on the first tick after a restore. A filesystem snapshot of the state directory on APFS or btrfs is an acceptable substitute; the daemon exposes the quiesce step on its own so a snapshot can be taken between pause and resume.

**Local-only work is the exposed state on a laptop.** Watcher snapshots stay on the machine until a change is published. That is the right privacy choice for a machine the human owns, and it means an agent's unpublished work lives on one disk. The mitigations are the backup operation above, publishing early to a private store, and the fact that each snapshot is small. On a disposable machine the rule inverts: a daemon in ephemeral mode streams every snapshot to the store as a private draft, visible only to its owner, so reclaiming the machine loses nothing.

**Store backup.** Blobs and operations are immutable and content-addressed; metadata in Postgres references them by hash. A store writes the blob first and the row after, and keeps a blob for the retention window after its last row died. So a restore puts the database back and leaves the bucket alone, and is proven by finding every blob the database names in it. A copy of the files made elsewhere reads the rows first and the objects after, inside the window ([ADR 0129](adr/0129-store-server.md) decision 8 and the amendment of 2026-12-31). Point-in-time recovery for Postgres covers the metadata, and versioning on the object bucket is a second net against a deletion nothing should have made. Garbage collection must never delete a blob younger than the backup retention window, or a restored database can reference a blob that is gone. The retention window is a store setting and GC reads it.

**Federation is the warm copy.** A store that tracks another store holds its changes, evidence, and provenance with signatures intact, so a fork store is a replica that also serves reads. A team that wants durability beyond backups runs a second store that tracks the first.

**Git export is the backup of last resort.** The landed projection exported to git survives the loss of every Reef component, and it loses exactly what git cannot represent: conflicts, evidence, provenance, and the operation log. This is stated so nobody mistakes a git mirror for a full backup.

**Keys.** Session private keys are never stored; a restore retires the daemon's authority key, so new keys come from a new one, while certificates already issued still verify. The keys the daemon holds to sign a workspace's provenance live only in its memory: a restart or a restore starts a new key in the same session. Operator identities are records, not keys. A store's own signing identity, used at landing, is the one key that must be backed up alongside the metadata.

### Scale

Everything is keyed by repository and there are no cross-repository transactions, so a store shards by assigning repositories to database instances, and the API tier is stateless and scales horizontally without change. The local daemon scales vertically only: one process owns one machine's workspaces, which is the right unit, and its limits are measured rather than assumed. The places that bind, in the order a growing fleet meets them:

- **The local daemon.** One filesystem watcher per workspace, bounded by inotify limits on Linux; one SQLite writer; jj-lib does blocking I/O inside async functions, so the daemon runs it on a dedicated thread pool. Hundreds of workspaces per machine is the target, and the Watchman backend exists for the point where per-workspace watchers stop scaling.
- **Subscription fan-out on the store.** Thousands of long-lived streams need a broker between the operation log and the connections, not database notifications. Presence has the same shape and lives in the same broker, in memory only.
- **Landing is serialized per repository.** One head, one queue. Throughput is batch size times batch rate, which is why the landing gate batches, computes the minimal check set, and transfers cheap evidence. Sharding the queue by commuting regions is a later step that depends on structural merge.
- **The symbol index is the largest store**, since indexers produce output per snapshot. It is keyed by file content hash so unchanged files share entries across snapshots.
- **One very large repository is the hard case**, because its landing head and operation log do not shard. The design names FoundationDB as the metadata store if one store must serve a monorepo at that scale.

Initial capacity targets. Each is measured by a load test ticket in its phase and revised from the measurement.

| Phase | Target |
| --- | --- |
| 1 | 200 workspaces with active watchers on one machine, each on a 10,000-file repository, with a write reaching the store as a snapshot within 5 seconds at that load (revised by R1.23's and R1.30's measurements: it holds on a 12-core Mac at 10,000 and at 100,000 files (p95 729 and 794 ms), since a notify watcher snapshot scans only the paths its events named (ADR 0026), and on 4-vCPU Linux and 3-vCPU macOS runners at 10,000 files; `docs/load-tests.md`) |
| 2 | 500 subscribers on one daemon receiving 1,000 operations per minute, each delivered within 100 ms (met by R2.22's measurement at p99, with a 2 s max: on a 12-core Mac, 500 operation and 500 presence subscribers received operations at p99 53 ms and presence at 57 ms, with nothing missed, the daemon reading each operation once into an in-memory broker (ADR 0038); `docs/load-tests.md`) |
| 4 | One store serving 1,000 concurrent agents across repositories at 10,000 operations per minute with p99 API latency under 200 ms, and 50 agents proposing against one repository without the landing queue growing without bound |

### Deployment topologies

The daemon does not care where it runs, and the human does not have to be on the machine the agents use. Three shapes are supported, and the protocol is the same in all of them.

| Topology | Where the daemon runs | Where the human is | Source of truth |
| --- | --- | --- | --- |
| Laptop | On the human's machine, reached over a local socket | The same machine, or a phone reaching the daemon's remote listener | The local store, optionally syncing to a shared store |
| Cloud VM | Inside the VM an agent runtime provisions, in ephemeral mode, pointed at a store | Anywhere, through the hosted web UI or the mobile app | The store; the VM holds only a cache and streams drafts up |
| Host and microVMs | On the host, serving snapshots into sandboxed guests over virtiofs or NFS and holding every lease | Anywhere, as above | The host daemon's store or a shared store |

**Ephemeral mode.** A daemon started with the ephemeral flag assumes its machine can disappear at any moment. Every snapshot it takes is streamed to the store as a private draft on the agent's change, visible only to the change's owner and never to the landing queue until proposed. Leases, workspace records, and the operation log entries it creates live in the store as well, so a new machine can resume the same change from the last snapshot. Nothing else about the daemon changes: the same API, the same watcher, the same backends.

**The human surface follows the store, not the daemon.** Before a store exists, a daemon can expose its API and web UI over TLS with a token so a phone or another laptop can reach it directly. Once a store exists, the hosted web UI and the mobile app talk to the store, which knows every daemon's state through the operation log and presence. Sign-offs from a device with no daemon are signed with a session key the store issues against the human's operator identity, so provenance and policy work the same whether the approval came from a desk or a phone.

**What Reef still does not do.** It does not provision the VM, start the agent, or hold the prompt. The runtime that does those things integrates through the API and the MCP server, and a runtime that runs in the cloud needs nothing from Reef beyond a daemon in its VM and credentials for a store.

## Technology choices

Rust end to end for the core, reusing existing open source components for the heavy pieces. The case for Rust is where the ecosystem already is: Jujutsu, gitoxide, tree-sitter bindings, BLAKE3, and Meta's Mononoke are all Rust, so any other language means rewriting or wrapping most of the foundation.

| Component | Choice | Why |
| --- | --- | --- |
| Data model, snapshots, op log, conflicts | [jj-lib](https://github.com/jj-vcs/jj) | Already implements working copy as commit, change IDs, the operation log, and stored conflicts. Apache 2.0 and designed to be embedded. |
| Hashing | [BLAKE3](https://github.com/BLAKE3-team/BLAKE3) in Reef's own backend; git SHA-1 while on jj's git backend | Parallel, fast on large trees, reference implementation in Rust. The switch comes with the store in phase four. |
| Chunking | FastCDC | Content-defined chunking so near-duplicate blobs share storage. |
| Git interop | [gitoxide](https://github.com/GitoxideLabs/gitoxide) | Pure Rust git with a native wire protocol. No shelling out, no libgit2. Jujutsu is already migrating to it. |
| Local metadata, leases, and indexes over the operation log and symbols | SQLite | Durable, queryable, one database per daemon keyed by repository, readable from every language. jj's operation log stays authoritative in the repository; SQLite indexes it. The query layer gets SQL for free. |
| Local object cache | Packfile-style files on disk, indexed in SQLite | Simple and inspectable, no second database engine. |
| Filesystem watching | notify crate, [Watchman](https://facebook.github.io/watchman/) as optional backend | notify covers inotify and FSEvents. Watchman scales better on large monorepos and jj already supports it. |
| Workspace materialization | overlayfs and reflinks via syscalls, APFS clonefile, NFS via [nfsserve](https://github.com/xetdata/nfsserve), FUSE via fuser, virtiofsd for microVMs | Each backend is a thin layer over syscalls. nfsserve is a pure Rust NFS server and is the macOS path, since EdenFS found FUSE too fragile there. |
| Structural merge | [tree-sitter](https://tree-sitter.github.io/), starting from [Mergiraf](https://mergiraf.org) | Mergiraf is an existing Rust structural merge tool on tree-sitter with per-language rules. Extend it rather than start over. |
| Symbol model for queries and diffs | [SCIP](https://github.com/sourcegraph/scip), tree-sitter tags as fallback | Cross-language symbol identity that survives moves. Indexers exist for the main languages. |
| Daemon API | gRPC over a Unix socket with [tonic](https://github.com/hyperium/tonic), protobuf schemas | Typed, streaming, and codegen produces the Python and TypeScript SDKs from one schema. Server streaming carries subscriptions to native clients; the web UI gets the same streams over gRPC-web or a WebSocket bridge. |
| MCP server | [rmcp](https://github.com/modelcontextprotocol/rust-sdk), the official Rust MCP SDK | A thin client of the gRPC API so agents and humans see the same state. |
| Evidence and provenance | [in-toto](https://in-toto.io) attestations in DSSE envelopes; ed25519 through ring; session keys certified by the daemon's authority ([ADR 0057](adr/0057-operator-identities-and-session-keys.md)); Sigstore keyless session keys, certified by Fulcio and verified offline through `sigstore-verify` with a ring provider ([ADR 0066](adr/0066-sigstore-keyless-session-keys.md)) ([ADR 0055](adr/0055-evidence-object-format.md)) | Standard formats that existing supply chain tooling already verifies. |
| Policy language | [CEL](https://cel.dev) via cel-rust (the `cel` crate, [ADR 0061](adr/0061-repository-policy-file.md)) | Non-Turing-complete, auditable, fast to evaluate at landing. Rego is the fallback if policies grow large. |
| Remote store | Rust service, Postgres for metadata, S3-compatible object storage for blobs, the same gRPC protocol as the daemon | Mononoke's shape. Postgres suffices for an open ecosystem store; FoundationDB only if one store must serve a Google-scale monorepo. |
| Web UI | TypeScript against React's API, run on Preact (`preact/compat`) for its size, one codebase served by the daemon and by remote stores | The same application renders local and shared views, so the two cannot drift. Generated gRPC-web client from the protobuf schemas. |
| Desktop app | [Tauri 2](https://tauri.app) | Rust backend links or supervises the daemon, binaries around 10 MB, native webview. Electron is the fallback if webview inconsistencies across platforms bite; the shell is cheap to swap because the UI is a web app. |
| CLI | clap | Emits brief JSON by default when stdout is not a terminal ([ADR 0045](adr/0045-brief-json-by-default.md)). |

**Build on jj-lib, not a fork of the jj binary.** The library is designed to be embedded and its maintainers want it used that way. Forking the CLI would carry UX decisions aimed at humans. Generic improvements such as the gitoxide migration and Watchman support go upstream; workspaces, leases, evidence, and the daemon stay in this project.

**SQLite over RocksDB for the daemon.** RocksDB is what EdenFS uses and scales further, but it is an opaque binary dependency. SQLite gives the history-as-a-database feature almost for free and the daemon's write rate is well within its range. Swap the hot path later only if profiling demands it.

**gRPC over a bespoke protocol.** Agents will be written in Python and TypeScript far more than Rust. Protobuf schemas keep the SDKs in sync with the daemon without hand-maintained bindings, and streaming covers long operations such as fetch and bisect.

**The two real risks are macOS and structural merge.** NFS loopback on macOS works in production at Meta but needs care around lock files and case insensitivity. Mergiraf covers around a dozen languages and its rules will need tuning for the overlapping insertions agents produce. Everything else in the table is well-trodden.

## Human interface

GitHub's interface is organized around commits, branches, and pull requests because it assumes a human wrote the code and a human will read every line. With agents, the human's job becomes directing work, approving landings on evidence, handling what agents cannot, and auditing afterward. The interface is organized around those four jobs. Everything else stays headless.

### What humans do

**Approve, not read.** The review surface opens on intent, then evidence, then diff, in that order. Intent is the task, the agent's summary, and the instruction that produced the change. Evidence is a panel showing which checks ran on which tree, who attested, whether policy is satisfied, which changed symbols are covered by tests that ran, what the tests themselves changed, and how outcomes differ from the base tree. The diff defaults to a symbol-level summary with affected call sites and expands to lines on demand. Most approvals never reach the line view.

**Review stacks, not commits.** A task decomposed into several changes shows as one proposal with the decomposition visible. The reviewer accepts the proposal or a prefix of its stack. Comments are addressed to the originating agent and resume its session, so a review comment is an instruction rather than a note for a human to act on later.

**Handle exceptions.** A triage inbox is the home page, not a feed. It has three buckets: needs you now (policy requires sign-off, a conflict nobody owns, an agent asking for help through an explicit help request that records what it tried and what it needs ([ADR 0083](adr/0083-help-requests.md), [comments](comments.md#help-requests)), a batch that failed bisect), watching (proposals you asked for, in flight), and landed since you last looked (a digest, not a list). Attention is the scarce resource and routing it is the interface's main job.

**Approve resolutions, not perform them.** Agents resolve conflicts. A conflict object is assigned automatically to a resolver, by default the originating agent of the later change, which sees base, both sides, and the task and instruction behind each. The resolution is a new snapshot that enters the normal proposal flow with its evidence, marked as a resolution so the reviewer sees both sides' provenance. Policy sets the tier per area: resolve and land, resolve and require approval, or ask before attempting. The resolver escalates to asking on its own when the two sides disagree about what to build rather than how, since that is a product decision ([ADR 0114](adr/0114-intent-conflict-escalation.md)). Policy caps attempts per conflict so a hard one cannot loop. A human can still take a conflict over and resolve it by hand, but that is the exception.

**Audit and explain.** For any line: why it exists, which task, which agent, which instruction, which evidence landed it. For any symbol: every change that touched it, filtered by agent, model, or time. Two history views, the curated landed history and the raw operation log, with a timeline to scrub and revert from.

**Operate the fleet.** A dashboard of proposals in flight, workspaces with owner, lease, and disk, the landing queue with batches and bisects in progress, the conflict queue, and which agent is on which change. Policy has an editor with simulation that shows which recent landings a proposed rule would have blocked ([docs/policy.md](policy.md#simulating-a-policy)).

### What shrinks or disappears

- **Branches** mostly leave the human interface. Changes and stacks replace them.
- **Pull requests** become proposals. A proposal is a change or stack, with its evidence, put forward for main. It is the change itself in its proposed state, identified by its change ID. CI results are replaced by verified evidence objects that show whether the attestor is trusted.
- **Commit messages** become agent summaries plus structured provenance. Humans rarely write them.
- **The file browser** stays but gains a time axis and symbol search, because that is how humans navigate agent-sized histories.

### Where it lives

Two surfaces over the same API, so a human and an agent always see identical state. Both render one web application, so they cannot drift.

| Surface | Role | Model |
| --- | --- | --- |
| Web UI | One codebase that runs in a browser against the local daemon (your stacks, your workspaces, what agents are doing in your repository now) or against a remote store (shared review, triage inbox, audit, fleet operation). Anyone running a store serves it. | Sapling's Interactive Smartlog, GitHub |
| Desktop app | A thin shell around the web UI, built with Tauri 2 so the Rust daemon ships inside it. Adds what only a native app can: OS notifications for the needs-you-now bucket, a menu bar view of fleet state, a bundled auto-updating daemon, one window for local and remote, and deep links from a notification or chat message to the exact proposal or conflict. | GitHub Desktop, Linear |
| Mobile app | The web UI itself, on the phone's Home Screen, served by the daemon's remote listener or the store. A native shell is a later choice. It carries the parts of the interface a human needs while away from a desk: the triage inbox, the proposal view, help requests and instruction replies, and sign-offs, all at phone width, with push notifications delivered through the daemon's remote listener or the store. The map, smartlog, and pipeline views stay on larger screens. | Linear, GitHub mobile |

The app shows and acts on repository state. It is not an agent runner. Agent runtimes integrate through the API and the MCP server, and an app that launched agents on tasks would be a different product with a different competitive set. Editors integrate through the same API if their vendors or the community want it; Reef ships no editor extensions. The desktop shell follows the web UI, since a desktop app carries its own costs in code signing, auto-update, and three platforms, and is only worth wrapping once the triage inbox has real proposals and landings to show.

### Live by default

Both surfaces subscribe to the operation log and the presence channel and never fetch on a timer. Live interfaces fail in predictable ways at fleet scale, so five rules apply everywhere.

- **One state color per object, used everywhere.** Draft, proposed, queued, testing, landed, failed, conflicted. A proposal looks the same in the inbox, the smartlog, and the pipeline.
- **Motion only for state change.** A thing animates when it moves between states and is otherwise still. Pulsing, spinners, and decorative activity are banned because at scale they become noise.
- **Nothing reorders under your cursor.** The inbox updates live but holds position while you read. New items arrive behind a visible count you accept.
- **Every live element links to its cause.** Anything that just changed opens its operation log entry and the agent that produced it.
- **Coalesce, never drop.** Thousands of events a minute are batched into frames and summarized in the feed, and the counts are always right.

Five views are live.

| View | Shows | Why it matters |
| --- | --- | --- |
| Map | The repository tree as a surface with agent activity shown spatially: which directories are hot now and which workspaces are where | Two agents in the same area are visible before they conflict, so the interface warns while avoiding the conflict is still cheap |
| Smartlog | Stacks and changes as a graph, updating as agents snapshot, propose, and land | The shape of work in flight at a glance |
| Landing pipeline | Queued, batched, testing, landed or bisecting, with batches as visible units | Where a proposal is and what is blocking it |
| Fleet panel | Each agent with its workspace, current change, lease health, and presence | Who is doing what, and what is stuck |
| Activity feed | The coalesced log with a scrubber to replay any period | Also the digest of what happened since you last looked |

### What stays headless

Everything agents do: creating and reclaiming workspaces, snapshotting, submitting, responding to review comments, resolving assigned conflicts, querying history, rebasing. Agents never see the interface. The design rule is that no state exists that the interface can show and the API cannot, and no action exists in the interface that is not one API call, so an agent could do anything a human does.

The review comment that becomes an instruction is the most powerful feature here and the easiest to abuse, since a casual note now spawns work and consumes compute. Comments are explicitly marked as instructions or as notes, and an instruction shows its estimated cost before it runs. R3.12 builds it ([ADR 0069](adr/0069-comments-and-instructions.md), [docs/comments.md](comments.md)): an instruction goes to the session that proposed the change, its estimate is what Reef recorded (check time, earlier instructions' agent time) with tokens and price stated as unknown, and the session takes it; Reef starts no agent.

## Open ecosystem

The system is open source and targets the whole ecosystem, not one organization's monorepo. That changes four things relative to the internal systems it borrows from.

**The hub is a protocol, not a service.** Anyone runs a store server for their repository the way anyone hosts a git remote. The daemon also works with no server at all, holding the full store locally. Stores federate: a fork is a store that tracks another store, and changes flow between them with their evidence attached.

**Trust is declared per repository.** No executor can be assumed trustworthy. Evidence is a signed attestation in the Sigstore style, and each repository's policy names the attestor identities it accepts. A solo developer trusts their own machine. A large project trusts its CI identity and nothing else. Evidence from an untrusted attestor is stored but carries no weight at landing.

**Git interop is the adoption path for years.** Humans review on GitHub and will for the foreseeable future. The native store must round-trip to git well enough that one person on a team can use the new system against a repository nobody else has heard of. This means speaking the git wire protocol natively rather than shelling out, exporting a clean landed history without agent noise, and importing teammates' git commits as changes whose IDs derive deterministically from the commit hash, so two people importing the same commit name the same change. Conflicts, evidence, and provenance do not survive export to git and are kept on the native side only. Until the landing service pushes landed history (R3.17), `reef publish` pushes a change to a review branch through jj-lib and the user's git ([docs/publishing.md](publishing.md), [ADR 0070](adr/0070-publishing-to-a-git-remote.md)), and `reef rebase` fetches trunk and brings a change onto it ([docs/rebasing.md](rebasing.md), [ADR 0071](adr/0071-rebasing-and-following-trunk.md)).

**Governance and licensing matter.** Apache 2.0 or similar, a published protocol specification separate from the reference implementation, and a conformance suite so alternative stores and clients can exist. The protocol is the product; the daemon is one implementation of it.

## Prior art

Every piece of this design exists somewhere. The contribution is combining them around the agent workload and adding the workspace, evidence, and API layers nobody has built.

| System | What we borrow | What it lacks for agents |
| --- | --- | --- |
| [Jujutsu](https://github.com/jj-vcs/jj) | Working copy as commit, stable change IDs, operation log, stored conflicts, git backend, Rust library design | Copy-on-write workspaces, leases, evidence, typed API, lazy store |
| [Pijul](https://pijul.org) and Darcs | Patch commutation theory; independence of changes as the basis for lock-free concurrency | Ecosystem, git interop, scale |
| [Sapling](https://sapling-scm.com), EdenFS, Mononoke | Lazy virtual checkouts at monorepo scale, server-side source of truth, scalable server | Designed around one company's infrastructure; no evidence or provenance model |
| Google Piper and CitC | Hub model with ephemeral cloud workspaces; proof that full clones are unnecessary | Closed, single-organization |
| [Bazel](https://bazel.build) remote cache | Tree hash as the key for build and test outputs, so unchanged parts are never rebuilt | Not a version control concern on its own |
| [Fossil](https://fossil-scm.org) | Tickets and wiki inside the repository, so task context lives next to the code | Single-writer model, no agent concurrency |
| [Sigstore](https://sigstore.dev) and in-toto | Signed attestation format and keyless identity for evidence | Not integrated with version control |
| [pnpm](https://pnpm.io) and Nix | Content-addressed shared dependency stores linked into many working directories | Not coordinated with workspace lifecycle |
| Git | Content-addressed Merkle storage, packfiles, the wire protocol, and the ecosystem we must interoperate with | Everything this document is about |

## Hard problems and open questions

- **Lossless git interop is the hardest engineering problem.** Jujutsu's git backend shows both the shape and the cost. Change IDs, conflicts, evidence, and provenance have no git representation. We need a clear rule for what is lost on export and how it is reconstructed on import, and a test suite that round-trips real repositories.
- **Structural merge is per-language work.** Each language needs a grammar, merge rules, and a formatter contract. Start with Python, TypeScript, Go, and Rust, measure how often the fallback fires, and expand from there.
- **Evidence can be forged by the agent that produced it.** Only attestations from executors the repository trusts carry weight. The executor must run in an environment the submitting agent cannot tamper with, which pushes toward hermetic builds and keyless signing. The version control system owns the attestation format, not the execution.
- **Published history must stay legible.** Agents produce enormous working histories. The landing projection must squash and summarize by policy without destroying the operation log that agents need for undo and audit.
- **macOS has no overlayfs.** APFS clones give copy-on-write at the file level but require materializing a snapshot once per machine. FUSE on macOS is fragile. Measuring real workspace creation times on both platforms is early work.
- **Lease tuning is a product decision.** Too short and a slow agent loses its workspace mid-task. Too long and disk fills. The snapshot-on-expiry design makes a wrong choice recoverable, but defaults still matter.
- **Semantic diffs need a stable symbol model.** Symbol-level queries across languages need a shared notion of a symbol and its location that survives renames and moves. Tree-sitter gives syntax, not semantics, so some of this will be heuristic.
- **Event volume and interface stability at fleet scale.** Hundreds of agents produce thousands of operations and presence updates a minute. Subscriptions must filter server-side, batch into frames, and summarize without losing counts, and the interface must stay stable under a reader's cursor while all of that arrives. The map's conflict warning depends on presence data that is deliberately not persisted, so its accuracy degrades exactly when the fleet is busiest.
- **What is the unit of review?** Humans today review branches. If agents produce many small changes with evidence attached, review may shift to intent and evidence rather than lines. The system should support both without deciding for the team.
- **Who runs the public stores?** The protocol allows anyone to host, but the ecosystem needs at least one reliable public store for the git interop story to be credible. This is a sustainability question more than a technical one.

## Roadmap

Build on Jujutsu's data model and crates rather than starting clean. Each phase ships something independently useful, and the first phase alone removes the worktree problem.

1. **Leased copy-on-write workspaces over Jujutsu.** A daemon that creates workspaces via overlayfs or APFS clones, snapshots on a watcher, heartbeats leases, and reclaims expired workspaces with a final snapshot. Shared dependency store mounting. This can ship as a standalone tool against existing jj repositories.
2. **Typed API and MCP server.** Structured status, snapshot, diff, log, and undo over a local socket, with the CLI rewritten as a client. Symbol-level diffs for the first supported languages. This is where agent token waste drops sharply.
3. **Evidence objects and landing gate.** The attestation format, trusted attestor policy, and a landing service that verifies evidence and rebases. Works against a self-hosted store or, in degraded form, against a git remote with evidence kept locally. The web UI's triage inbox ships here, and the desktop shell follows once the inbox has real proposals and landings to show, with the web UI on the phone's Home Screen so a human can triage, answer, and approve from a phone while agents run in the cloud.
4. **Shared lazy object store.** A store server speaking the native protocol, with lazy fetch into the local cache and federation between stores. Full clones become optional.
5. **Structural merge.** Tree-sitter based merge for Python, TypeScript, Go, and Rust, with measured fallback rates guiding which languages come next.
6. **Protocol specification and conformance suite.** Published once the first four phases have stabilized in practice, so alternative implementations can exist.

Reef is a separate project that depends on jj-lib, not a contribution to Jujutsu itself. A separate project moves faster, and generic improvements are upstreamed as they prove out. The technology section records the decision.
