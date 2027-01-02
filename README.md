# Reef

[![CI](https://github.com/reef-vcs/reef/actions/workflows/ci.yml/badge.svg)](https://github.com/reef-vcs/reef/actions/workflows/ci.yml)

**Version control for fleets of coding agents.**

Reef keeps git's content-addressed storage and replaces git's working model with one suited to many concurrent, speculative, token-constrained authors. The name is the metaphor: a durable structure built by countless small organisms.

Reef runs on your existing git and [Jujutsu](https://github.com/jj-vcs/jj) repositories. Each agent gets its own copy-on-write workspace, leased to one process and snapshotted after every write, so an agent that dies loses nothing and leaves no worktree behind. Agents read and change history through a typed API, an MCP server, and a CLI whose errors name the next command. A change carries signed evidence of the checks that ran on its exact tree, and a repository's policy decides what lands. The landing service batches proposals, bisects a failing batch to its culprit, and can push landed history to an ordinary git remote. Agents resolve conflicts under tiers the policy sets. A person steers the fleet from a triage inbox in the browser, a desktop app, or a phone, and signs off with a passkey.

> Status: [0.6.0](https://github.com/reef-vcs/reef/releases/tag/v0.6.0) (2026-12-30) is the latest release, with prebuilt binaries for macOS and Linux, a desktop app, and Python and TypeScript SDKs. Phase 3 (evidence, proposals, and landing) is complete, and all ten of its exit criteria are met. [docs/dev-phases.md](docs/dev-phases.md#phase-3-evidence-proposals-and-landing) lists the test for each and the real-phone check that the phone criterion still lacks. The CLI is not stable yet. Start with the [quickstart](docs/quickstart.md).

## Why

Git was designed for a few dozen humans making a few commits a day. Agents break every assumption behind that design.

- **Commit volume rises by orders of magnitude.** Thousands of small changes a day from dozens of concurrent writers. Anything that costs O(repository size) becomes the bottleneck.
- **Most work is speculative.** An agent tries several approaches and keeps one. Branching, snapshotting, and discarding must be nearly free.
- **The consumer of history is also an agent.** Tokens are a performance metric. A diff that costs 40k tokens to read is slow no matter how fast it computed.
- **Conflicts are routine.** Two agents editing the same file at once is the normal case. A conflict that halts an agent in a modal state halts the fleet.
- **Trust shifts from author to evidence.** No human can review every line. A change must carry verifiable evidence of which tests ran on exactly this tree.
- **Git ceremony is waste.** Staging areas, detached HEADs, and parsing porcelain output burn tokens and cause errors. Agents want a typed API.

Git worktrees, the current answer to agent isolation, make the problem concrete: every worktree is a full copy, its dependency directories dwarf the source, it has no owner and no expiry, and it holds the only copy of uncommitted work, so nobody dares delete one.

## What Reef does differently

1. **Snapshots, not commits.** The working copy is always a snapshot. No staging area, no uncommitted state.
2. **Stable identity, mutable content.** A change has a permanent ID that survives rebase and amendment.
3. **Conflicts are first-class objects.** A conflicted merge still produces a valid snapshot. It can be stored, delegated to a resolver, or fixed later. Nothing blocks.
4. **Everything is undoable.** A global operation log records every mutation, so any agent action reverts in one call (`reef undo <op>`).
5. **Workspaces are caches, not truth.** Working directories are leased, copy-on-write, and reclaim themselves when the agent goes away. Deleting one loses nothing.
6. **Hub and ephemeral workspaces.** One authoritative store per repository with lazy-fetching clients, so full clones are the exception. Phase 4 builds this. Today each repository is a full local clone.
7. **Evidence rides with the change.** Test results and build hashes are signed, content-addressed objects linked to the snapshot they were computed on. Landing is gated on evidence, not on who pushed.
8. **API first, CLI second.** A local daemon speaks a typed protocol. The CLI and an MCP server are thin clients. No agent should ever regex a log.

A **proposal** is the unit of review: a change or stack of changes, with its evidence, put forward for main. It is the change itself in its proposed state, identified by its change ID. There are no pull requests.

## What runs today

0.1.0 shipped Phase 1, 0.2.0 to 0.4.0 shipped Phase 2, and 0.5.0 shipped Phase 3. The [CHANGELOG](CHANGELOG.md) has each release's details.

### Run agents in workspaces

- **A local daemon** (`reef daemon run|start|stop|status`) serves many repositories over a Unix socket. The first `reef` command in a checkout registers it, and in a plain git checkout adds jj's side of a colocated repository (`.jj/` plus one line in `.git/info/exclude`).
- **Leased workspaces.** `reef ws run -- <command>` runs a command in a fresh workspace, heartbeats its lease while the command runs, and releases the workspace on exit. `reef ws create` makes one in a second or two on a 100k-file repository, and `reef ws list|inspect|move|release` manage them. When an agent dies, its lease expires, a final snapshot lands in the store, and the directory is reclaimed ([docs/benchmarks.md](docs/benchmarks.md)).
- **Copy-on-write backends.** APFS clones on macOS, kernel overlayfs or fuse-overlayfs on Linux, reflink clones on btrfs and XFS, and a plain copy everywhere else. A workspace costs disk in proportion to what the agent changed.
- **Continuous snapshots.** A filesystem watcher snapshots each workspace through jj-lib after every write. Snapshots stay on the machine until you publish a change or push landed history.
- **Shared dependency stores.** A `reef.toml` declares stores such as `node_modules` or `target`. `reef store build` builds one and seals it, and the daemon mounts it read-only into every workspace whose lockfile matches.
- **Machine limits.** `reef ws run` hands builds the daemon's jobserver, so five agents building at once stay within the cores ([docs/build-limit.md](docs/build-limit.md)). Below a free-space floor, new workspaces and store builds are refused, naming the idle workspace whose release frees the most ([docs/disk.md](docs/disk.md)). `reef ws gc` runs on a timer. `reef backup` copies the daemon's state while agents keep writing, and `reef restore` brings it back.

### See and undo what agents did

- **Changes without jj.** `reef status`, `log`, `show`, `diff`, `describe`, `abandon`, `op log` and `undo` read and revert what agents did, from a workspace or the checkout. `reef ws map` shows where every active workspace is working and which of them change the same files.
- **History by file and symbol.** A tree-sitter index covers Python, TypeScript and JavaScript, Go, and Rust, and accepts uploaded SCIP indexes. `reef diff --symbols` names the definitions a change touched and the call sites they affect. `reef history` answers which changes touched a file or symbol and how each ended, and `reef explain` names the change, agent, and instruction behind a line ([docs/explain.md](docs/explain.md)).
- **Agent-scoped undo.** An agent undoes only its own operations. A person undoes any, from a terminal or from the web UI with one passkey touch, and a change built on what an undo takes back keeps its ID and gets a conflict for its owner ([docs/undo.md](docs/undo.md)).
- **Live state.** `reef op watch` streams the operation log and `reef presence watch` shows what each agent is doing now: its activity, the files it is editing, and its lease. With 500 subscribers at 1,000 operations a minute, p99 delivery is 53 ms ([docs/load-tests.md](docs/load-tests.md)).
- **A local web UI.** `reef ui` opens the fleet in your browser at `http://<16 hex>.reef.localhost:17333`: each repository's smartlog, workspaces, agents and activity, a map of where every workspace's change is, a file browser, and a scrubber that replays any page at a past operation.

### Connect your agent

- **`reef init`** writes Reef's instructions to `AGENTS.md` and to the files of each agent it detects (`--agents all` writes for every one), and adds the MCP server for those of Claude Code, Codex and opencode. Later agent sessions then start in a workspace without being told. `reef init --check` in CI keeps those files current.
- **An MCP server.** `reef mcp` serves the API to an agent harness over stdio, as tools named after its RPCs: workspaces, status, diffs, files, history, proposals, landing, help requests, and a tool that waits for other agents' operations.
- **Harness packages.** A Claude Code plugin and a Codex plugin from this repository, and the MCP server on the MCP registry. A harness that isolates sessions in git worktrees can ask Reef for workspaces instead ([docs/workspace-provider.md](docs/workspace-provider.md)).
- **Output sized for agents.** Piped output is brief JSON with only the keys an agent acts on, and `reef --help` is one short screen. In live Claude Code runs, answering "what is the state of this repo" took a seventh of the tokens git did ([docs/token-benchmark.md](docs/token-benchmark.md)). `reef schema` prints the commands, MCP tools and API as JSON Schema.
- **Python and TypeScript SDKs.** `pip install reef-vcs` and `npm install reef-vcs` give every API call as a typed method, generated from the schema ([Python](docs/python-sdk.md), [TypeScript](docs/typescript-sdk.md)).
- **Remote access.** A daemon in a VM serves the same API and web UI to another machine over TLS with a scoped, revocable token.

### Decide what counts as proof

- **Evidence.** A signed claim that a check passed, failed, or reached no verdict on one git tree: an in-toto statement in a DSSE envelope, signed with ed25519. Evidence stays on a change across a rebase that keeps the tree, and every read checks the signature again. Logs and reports go in an artifact store with retention ([docs/evidence.md](docs/evidence.md)).
- **Identities.** Each key answers to a person or CI pipeline. The daemon certifies short-lived session keys, and a CI job can sign keylessly through Sigstore, bound to its exact workflow ([docs/identity.md](docs/identity.md)).
- **Provenance.** Every commit the daemon records gets a signed record of its workspace and session, and of the model, harness, task and instruction hash the client declared. Claude Code's `reef` plugin declares each prompt's hash and the model for you. Records stay in the daemon's database, never in the commit; a `[history]` table can name the agents in landed messages ([docs/provenance.md](docs/provenance.md)).
- **Executors.** `reef job submit` asks for checks on a tree. `reef executor run` claims jobs, runs each check in a sandbox (Seatbelt on macOS, bubblewrap on Linux) with no network, and returns signed evidence, on a laptop or in CI ([docs/executor.md](docs/executor.md)).
- **Repository policy.** `reef-policy.toml` says whose evidence counts, which checks a change needs for which paths, which areas need a person's sign-off, and how conflicts are resolved, with CEL for the rest. The destination's policy applies, never the change's own. `reef policy eval` says what a change still needs, and `reef policy simulate` replays recent landings under a proposed policy. Rules can carry evidence across an unchanged rebase, scope checks per target, skip targets a diff cannot affect, and cap compute per proposal and agent ([docs/policy.md](docs/policy.md)).

### Propose and land

- **Proposals.** `reef propose` puts a change, with the changes below it, forward for main. A reviewer can decline it with a reason, and `reef proposal list` and `show` say what each waits for ([docs/proposals.md](docs/proposals.md)).
- **The landing gate.** `reef land` lands a proposal only if the destination's policy allows it, and a refusal names every evidence object that did not count and why. The daemon asks executors for the checks a proposal lacks, and where the policy sets `[landing] automatic = true`, it lands what the gate allows with no further command ([docs/landing.md](docs/landing.md)).
- **Batching and bisect.** Queued changes land in batches, checked again on the tree they land as. A failing batch is bisected: its passing prefix lands, and the change that broke it returns to its owner with the failing check. A person's change lands ahead of the agents' queued behind it.
- **Stacks.** A task split into several changes lands as a stack, one commit per change, or as the prefix that passes. When a change below others is amended, the ones above follow and keep their IDs, and one that no longer applies gets a conflict for its owner.
- **History on your git host.** Landed history is one commit per change, and a `[history]` table writes each message as the change's description with `Reef-Change` and `Reef-Landing` trailers. With `[landing] push = "origin"`, Reef pushes landed history to that git remote after each landing, fast-forward only. Evidence, provenance and conflicts stay local; only the `agents` and `signoffs` trailers, which are off by default, put agents' and reviewers' names in pushed messages. `reef publish` pushes a change to a `reef/<id>` branch for review in an ordinary pull request ([docs/publishing.md](docs/publishing.md)).
- **Revert.** `reef revert` makes a change that takes landed commits out. The destination's policy judges it like any change, and it lands only on a person's passkey touch on the revert itself, never automatically ([docs/landing.md](docs/landing.md#reverting-a-landing)).
- **A way out.** A repository in Reef's own format (experimental) is written out as an ordinary git repository by `reef repo export`, its git ids the same on every machine ([docs/leaving.md](docs/leaving.md)).

### Resolve conflicts with agents

- **Conflict objects.** A conflicted commit reads as data: each side and base, the commit each came from, and who wrote it. `reef conflict list` and `show` read them ([docs/conflicts.md](docs/conflicts.md)).
- **Assigned resolvers.** Each conflict goes to the session that made it. When that session ends, the conflict joins a queue that another agent claims from (`reef conflict claim --next`), and a person can take any conflict over.
- **Tiers and attempt caps.** The policy says, per area, whether an agent's resolution lands on its own, needs a person's sign-off, or needs a go-ahead before the agent tries, and how many attempts it gets. A resolver that finds the sides want different behavior asks a person (`reef ask --reason intent`) instead of picking one.
- **Backpressure.** A new change cannot pile on more unresolved conflicts than `[conflicts] ancestors` allows.

### Steer from the inbox, the desktop, or a phone

- **The triage inbox.** One page shows what needs you now across every repository: an agent asking for help, a proposal waiting on your sign-off, a landing that came back, a conflict nobody owns. Below it are the work in flight and a digest of what landed since you last looked. `reef inbox` prints the same for a terminal ([docs/inbox.md](docs/inbox.md)).
- **Help requests and instructions.** An agent asks with `reef ask` or the MCP tool `ask_for_help`, and your answer goes back to the session that asked. `reef comment add --instruction` sends work to the session that made a change, after an estimate you confirm. A webhook tells a runner you control that work waits, so it can resume or restart the session, and Reef never starts an agent itself ([docs/comments.md](docs/comments.md), [docs/webhooks.md](docs/webhooks.md)).
- **Review in the browser.** A proposal's page shows its intent, its evidence, its test changes, and what changed by definition. **Accept** signs off with one passkey touch and asks to land it, **Decline** takes a reason, and **Comment** writes a note or an instruction. The web UI also shows the landing pipeline, each conflict's sides, and the landed history with undo and revert behind a passkey touch.
- **Passkey sign-off.** A sign-off takes a touch of a passkey that approves exactly that sign-off. A policy counts it only from passkeys the destination pins, so a passkey an agent registers does not count ([docs/identity.md](docs/identity.md#passkeys-and-verified-presence)).
- **The desktop app.** Reef.app for macOS and Linux puts the inbox in the menu bar or tray and posts a banner the moment an agent asks for help or a proposal waits on you, once for each, even across restarts ([docs/desktop.md](docs/desktop.md)).
- **Reef on your phone.** `reef remote pair` puts the web UI on a phone's Home Screen, served by your own daemon with no app store and no relay: the inbox, every proposal and its diff, push notifications for what needs you, and decisions with the phone's own passkey ([docs/phone.md](docs/phone.md)).

## Install

**Ask your agent.** In the repository you want to use Reef in, give your coding agent (Claude Code, Codex, Cursor, or any agent with a shell) this prompt:

```text
Install Reef from https://github.com/reef-vcs/reef, then run `reef init` in this repository and walk me through anything I still need to do.
```

The agent finds the installer below and runs it. `reef init` then registers the repository, starts Reef's daemon, and writes Reef's instructions for your agents. In a team's repository, `reef init --local` sets Reef up for you alone and edits no file git tracks ([quickstart](docs/quickstart.md#try-reef-in-a-shared-repository)). In the [onboarding benchmark](docs/onboarding-benchmark.md), Claude Code agents that had never seen Reef, given only that link, installed it and finished a task in a workspace in a median of five or six tool calls (measured before 0.1.0).

**Or install it yourself.** The prebuilt binaries are for macOS and Linux on arm64 and x86_64. The Linux binaries are static, so they run in any container.

```sh
curl -fsSL https://raw.githubusercontent.com/reef-vcs/reef/main/install.sh | sh   # ~/.local/bin, no sudo
brew install reef-vcs/tap/reef
cargo binstall --git https://github.com/reef-vcs/reef reef-vcs reef-daemon
```

The installer checks the tarball against the release's `SHA256SUMS` and never prompts. The [quickstart](docs/quickstart.md#install) has the installer's options, the system requirements, and how to check a tarball's build provenance with `gh attestation verify`.

**The desktop app.** The release carries Reef.app as a `.dmg` for macOS and as `.deb` and `.rpm` packages for Linux on `x86_64` and `aarch64`. The Linux packages and `SHA256SUMS` are signed with the release GPG key, fingerprint `B561 CFE8 E0F1 3A60 7C54  4DB4 C3A1 A1BB 91BD FF43`. `apt` and `dnf` do not check that signature on a file installed by path, so check it first: [docs/desktop.md](docs/desktop.md#install) has the commands. Beyond the signed `SHA256SUMS`, the tarballs carry no signature of their own, and the macOS app is signed ad hoc and not notarized, until R4.17. To put Reef on a phone, follow [docs/phone.md](docs/phone.md#set-it-up).

**From source**, with Rust 1.97.1 or later: `cargo install --locked --git https://github.com/reef-vcs/reef reef-vcs reef-daemon` installs `reef` and `reef-daemon`, the daemon it runs. It builds `main`, which can be ahead of the release. A build from source has no web UI unless you run `just web-build` (Node 24) first.

**Upgrading.** A new release's daemon can migrate its database one way. From 0.5 or earlier, follow [Upgrading from 0.5](CHANGELOG.md#upgrading-from-05) before you replace the binaries: the old `reef backup` can delete files. From 0.4 or earlier, it says which steps of [Upgrading from 0.4](CHANGELOG.md#upgrading-from-04) to add. From an older release, also follow the upgrade section of each release in between in the [CHANGELOG](CHANGELOG.md).

Once installed, in a git or jj repository, `reef ws run -- <your agent command>` runs an agent in a fresh workspace. `reef` alone prints the [agent guide](docs/agent-guide.md), `reef here` says which workspace you are in and what to do next, and `reef --help` lists the rest. Output is brief JSON when stdout is not a terminal (`-o json` for every field), and an error with a known fix carries it as `hint` and `next`, a command to run.

## Roadmap

Reef builds on Jujutsu's data model and Rust crates rather than starting clean. Each phase ships something useful on its own.

1. **Leased copy-on-write workspaces.** Done in 0.1.0.
2. **Typed API, MCP server, and live state.** Done in 0.2.0 to 0.4.0.
3. **Evidence, proposals, and landing.** Done in 0.5.0. The Windows desktop app waits on RX.05, and store-distributed phone apps and signed binaries on R4.17.
4. **Shared lazy object store** (next). A store server speaking the native protocol, with lazy fetch into the local cache and federation between stores.
5. **Structural merge.** Tree-sitter based merge, starting from [Mergiraf](https://mergiraf.org), for Python, TypeScript, Go, and Rust.
6. **Protocol specification and conformance suite.** Published once the first four phases have stabilized, so alternative implementations can exist.

## Scope

Reef targets the open ecosystem, not one organization's monorepo. The hub is a protocol anyone can host, trust is declared per repository, and git interop is the adoption path: one person on a team should be able to use Reef against an ordinary GitHub repository nobody else has heard of.

Non-goals: replacing GitHub or any review platform, running builds or tests, or being a hosted service.

## Repository layout

- `crates/reef-error`: the error conventions every crate shares: error kinds, classification, and advice.
- `crates/reef-lib`: core library. Data model, jj-lib embedding, snapshots, operation log, undo.
- `crates/reef-api`: the API schema, `reef.api.v1` (`proto/reef/api/v1`), and its generated Rust clients and servers ([ADR 0029](docs/adr/0029-daemon-api-v1.md)).
- `crates/reef-client`: the thin client of the API, its stable JSON, and how to find the daemon, with no jj-lib ([ADR 0033](docs/adr/0033-thin-client.md)).
- `crates/reef-broker`: bounded in-memory rings that read a log once and fan it out to the streams that follow it, with no jj-lib ([ADR 0038](docs/adr/0038-subscription-broker.md)).
- `crates/reef-symbols`: tree-sitter tag extraction and SCIP normalization for the symbol index ([ADR 0042](docs/adr/0042-symbol-index.md)).
- `crates/reef-evidence`: the evidence format: signed in-toto statements in DSSE envelopes (evidence about a tree, session-key certificates, provenance records), with signing and checking, and no jj-lib ([ADR 0055](docs/adr/0055-evidence-object-format.md)).
- `crates/reef-executor`: the reference executor behind `reef executor`: declarations, tree checks, the sandbox and the claim loop, a client of the daemon with no jj-lib ([ADR 0060](docs/adr/0060-reference-executor.md)).
- `crates/reef-policy`: repository policy: `reef-policy.toml`'s format, Reef's static check and cost bound over its CEL, and the evaluator, with no jj-lib ([ADR 0061](docs/adr/0061-repository-policy-file.md)).
- `crates/reef-web`: the web UI's built assets, embedded in the daemon, or a placeholder page when the UI was not built ([ADR 0047](docs/adr/0047-web-ui-transport-and-local-listener.md)).
- `crates/reef-shell`: the desktop app's core with no UI toolkit: its connection to the daemon, which items it announces, its menu and its links ([ADR 0093](docs/adr/0093-the-desktop-shell-and-raised-items.md)).
- `crates/reef-daemon`: the local service and the `reef-daemon` binary. Workspaces, materialization backends, watchers, leases, garbage collection, shared stores, evidence and artifacts, identities and session keys, provenance records, landing, conflicts, the inbox, and the gRPC services.
- `crates/reef-vcs`: the `reef` binary, built on `reef-client` alone, and an umbrella library re-exporting the API and the client.
- `crates/reef-testing`: unpublished test fixtures and the synthetic repository generator.
- `web/`: the web UI app, built into `crates/reef-web` ([ADR 0047](docs/adr/0047-web-ui-transport-and-local-listener.md)).
- `shell/`: the desktop app, a Tauri window around the web UI built on `crates/reef-shell` ([docs/desktop.md](docs/desktop.md)).
- `sdk/python` and `sdk/typescript`: the Python and TypeScript SDKs, generated from the API schema ([ADR 0054](docs/adr/0054-sdks.md)).

## Design

The full design document is at [docs/design.md](docs/design.md). The work is broken into phases and tickets in [docs/dev-phases.md](docs/dev-phases.md), and each phase's tickets have implementation briefs under [docs/dev-tickets](docs/dev-tickets/phase-3/README.md), written so that an agent can pick one up and build it.

Architecture decisions are recorded in [docs/adr](docs/adr/README.md).

Benchmarks, what they measure, and their baseline numbers are in [docs/benchmarks.md](docs/benchmarks.md); the crash, reclaim, and load tests at 200 workspaces are in [docs/load-tests.md](docs/load-tests.md).

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) for setup, workflow, and the DCO sign-off every commit needs. Open work is Phase 4's rows in [docs/dev-phases.md](docs/dev-phases.md#phase-4-shared-lazy-object-store); the briefs for the foundation, R4.01 and R4.03, and for the store server, R4.02, are in [docs/dev-tickets/phase-4/](docs/dev-tickets/phase-4/README.md), and Phase 3's follow-ups are the issues labeled [`phase-3`](https://github.com/reef-vcs/reef/issues?q=is%3Aissue+is%3Aopen+label%3Aphase-3).

## License

[Apache 2.0](LICENSE).
