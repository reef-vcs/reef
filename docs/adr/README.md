# Architecture decision records

An architecture decision record (ADR) captures one decision: the context that forced it, what was decided, its consequences, and the alternatives that lost. Write one for any choice of dependency, protocol, storage format, on-disk layout, or public API shape that a later contributor could reasonably ask "why" about; not for implementation details inside one module.

Files are named `NNNN-kebab-title.md` with a four-digit number that is never reused or renumbered. Numbers are allocated in the ticket that calls for the ADR, so tickets running in parallel do not collide. Start from [0000-template.md](0000-template.md).

Statuses are `proposed`, `accepted`, `superseded by NNNN`, and `deprecated`. After acceptance an ADR is edited only to change its status or add a superseded note; new information goes in a new ADR.

Backfilled ADRs restate [design.md](../design.md). Anything they add that design.md does not state is marked *(addition)*.

This index is maintained by hand. Every PR that adds an ADR or changes a status updates the table. A title in the table matches the ADR's heading; a reserved row names its ticket until the ADR exists.

| ADR | Title | Status |
| --- | --- | --- |
| [0001](0001-record-architecture-decisions.md) | Record architecture decisions | accepted |
| [0002](0002-build-on-jj-lib.md) | Build on jj-lib rather than forking jj or starting clean | accepted |
| [0003](0003-sqlite-for-daemon-metadata.md) | SQLite for daemon metadata, leases, and indexes | accepted (amended by [0128](0128-reef-object-backend.md)) |
| [0004](0004-grpc-over-unix-socket.md) | gRPC with tonic over a Unix socket for the daemon API | accepted |
| [0005](0005-tauri-desktop-shell.md) | Tauri 2 for the desktop shell | accepted (amended by [0095](0095-paired-devices.md)) |
| [0006](0006-cel-for-policy.md) | CEL for repository policy | accepted |
| [0007](0007-crate-layout.md) | Crate layout | superseded by [0033](0033-thin-client.md) |
| [0008](0008-jj-lib-embedding-findings.md) | jj-lib embedding findings | accepted |
| [0009](0009-error-and-logging-conventions.md) | Error and logging conventions | accepted (amended by [0129](0129-store-server.md)) |
| [0010](0010-dco-instead-of-cla.md) | DCO instead of CLA | accepted |
| [0011](0011-hash-and-object-backend-by-phase.md) | Hash function and object backend by phase | accepted (amended by [0128](0128-reef-object-backend.md)) |
| [0012](0012-daemon-process-model-and-threading.md) | Daemon process model and threading | accepted |
| [0013](0013-daemon-state-directory-and-configuration.md) | Daemon state directory and configuration | accepted |
| [0014](0014-workspace-model-on-jj.md) | Workspace model on jj | accepted |
| [0015](0015-materialization-backends-and-base-cache.md) | Materialization backends and the base cache | accepted |
| [0016](0016-overlayfs-privilege-tiers.md) | overlayfs on Linux: privilege tiers | accepted |
| [0017](0017-daemon-api-v0-and-error-mapping.md) | Daemon API v0 and error mapping | superseded by [0029](0029-daemon-api-v1.md) |
| [0018](0018-snapshot-staleness-and-divergence.md) | Snapshot staleness and divergence | accepted |
| [0019](0019-leases-and-reclaim.md) | Leases and reclaim | accepted |
| [0020](0020-local-backup-format.md) | Local backup format | accepted (amended by [0128](0128-reef-object-backend.md)) |
| [0021](0021-workspace-spec-file.md) | Workspace spec file | accepted |
| [0022](0022-shared-dependency-stores.md) | Shared dependency stores | accepted |
| [0023](0023-watchman-as-the-large-repository-watcher.md) | Watchman as the large-repository watcher | accepted |
| [0024](0024-repository-onboarding.md) | Repository onboarding: implicit registration and jj alongside git | accepted (amended by [0128](0128-reef-object-backend.md)) |
| [0025](0025-agent-facing-cli-contract.md) | Agent-facing CLI contract | accepted |
| [0026](0026-narrowed-notify-snapshots.md) | Narrowed notify snapshots | accepted |
| [0027](0027-trust-boundaries-in-phase-1.md) | Trust boundaries in Phase 1 | accepted |
| [0028](0028-watch-attachment-off-the-create-path.md) | Watch attachment off the create path | accepted |
| [0029](0029-daemon-api-v1.md) | Daemon API v1 | accepted (amended by [0127](0127-store-protocol.md)) |
| [0030](0030-reads-over-jj-state.md) | Reads over jj state | accepted |
| [0031](0031-writes-over-jj-state.md) | Writes over jj state | accepted |
| [0032](0032-files-without-a-workspace.md) | Files without a workspace | accepted |
| [0033](0033-thin-client.md) | Thin client | accepted |
| [0034](0034-cli-over-the-vcs-services.md) | CLI over the VCS services | accepted |
| [0035](0035-mcp-server.md) | MCP server | accepted |
| [0036](0036-operation-log-subscriptions.md) | Operation log subscriptions | accepted (amended by [0127](0127-store-protocol.md)) |
| [0037](0037-presence-channel.md) | Presence channel | accepted |
| [0038](0038-subscription-broker.md) | Subscription broker | accepted (amended by [0127](0127-store-protocol.md)) |
| [0039](0039-carrying-edits-through-a-write.md) | Carrying edits through a write | accepted (amended by [0123](0123-reading-back-a-conflicted-check-out-whose-state-was-not-saved.md)) |
| [0040](0040-gc-and-the-users-jj-workspaces.md) | GC and the user's jj workspaces | accepted |
| [0041](0041-gc-on-a-timer.md) | GC on a timer | accepted |
| [0042](0042-symbol-index.md) | Symbol index | accepted |
| [0043](0043-symbol-level-diff.md) | Symbol-level diff | accepted |
| [0044](0044-history-index-and-query-layer.md) | History index and query layer | accepted |
| [0045](0045-brief-json-by-default.md) | Brief JSON by default | accepted |
| [0046](0046-replay.md) | Replay | accepted |
| [0047](0047-web-ui-transport-and-local-listener.md) | Web UI transport and local listener | accepted (amended by [0094](0094-the-pinned-web-origin.md), [0095](0095-paired-devices.md)) |
| [0048](0048-status-from-the-watchers-journal.md) | Status from the watcher's journal | accepted |
| [0049](0049-remote-listener.md) | Remote listener | accepted (amended by [0095](0095-paired-devices.md), [0129](0129-store-server.md)) |
| [0050](0050-published-schemas.md) | Published schemas | accepted |
| [0051](0051-task-first-help.md) | Task-first help | accepted |
| [0052](0052-harness-packages.md) | Harness packages | accepted (amended by [0126](0126-init-local.md)) |
| [0053](0053-workspace-provider-contract.md) | Workspace provider contract | accepted (amended by [0122](0122-ws-create-holds-its-lease.md)) |
| [0054](0054-sdks.md) | SDKs | accepted |
| [0055](0055-evidence-object-format.md) | Evidence object format | accepted (amended by [0127](0127-store-protocol.md), [0128](0128-reef-object-backend.md)) |
| [0056](0056-evidence-artifact-store-and-retention.md) | Evidence artifact store and retention | accepted (amended by [0129](0129-store-server.md)) |
| [0057](0057-operator-identities-and-session-keys.md) | Operator identities and session keys | accepted (amended by [0127](0127-store-protocol.md)) |
| [0058](0058-provenance-records.md) | Provenance records | accepted (amended by [0128](0128-reef-object-backend.md)) |
| [0059](0059-executor-protocol.md) | Executor protocol | accepted (amended by [0128](0128-reef-object-backend.md)) |
| [0060](0060-reference-executor.md) | Reference executor | accepted |
| [0061](0061-repository-policy-file.md) | Repository policy file | accepted (amended by [0094](0094-the-pinned-web-origin.md), [0097](0097-independent-test-authorship.md)) |
| [0062](0062-policy-simulation.md) | Policy simulation | accepted |
| [0063](0063-change-lifecycle.md) | Change lifecycle | accepted (amended by [0127](0127-store-protocol.md)) |
| [0064](0064-landing-service-local.md) | Landing service, local | accepted (amended by [0127](0127-store-protocol.md)) |
| [0065](0065-conflict-objects.md) | Conflict objects | accepted |
| [0066](0066-sigstore-keyless-session-keys.md) | Sigstore keyless session keys | accepted |
| [0067](0067-batching-and-bisect.md) | Batching and bisect | accepted |
| [0069](0069-comments-and-instructions.md) | Comments and instructions | accepted |
| [0068](0068-resolver-assignment.md) | Resolver assignment and queue | accepted |
| [0070](0070-publishing-to-a-git-remote.md) | Publishing to a git remote | accepted |
| [0071](0071-rebasing-and-following-trunk.md) | Rebasing, fetching, and following trunk | accepted |
| [0072](0072-default-workspace-root.md) | Default workspace root outside the state directory | accepted |
| [0073](0073-laptop-resource-budget.md) | Five tickets at once on a standard laptop | accepted (amended by [0074](0074-build-limit-jobserver.md), [0076](0076-disk-accounting.md)) |
| [0074](0074-build-limit-jobserver.md) | The build limit: one FIFO, recovered by its holders | accepted |
| [0075](0075-landed-history-projection.md) | Landed history projection | accepted |
| [0076](0076-disk-accounting.md) | Disk accounting: one walk per workspace, a floor that reads statvfs first | accepted |
| [0077](0077-pushing-landed-history.md) | Pushing landed history to a git remote | accepted |
| [0078](0078-stacks.md) | Stacks | accepted |
| [0079](0079-overlaps.md) | Overlaps from open changes' paths | accepted |
| [0080](0080-here-walks-the-lifecycle.md) | `reef here` walks the change's lifecycle | accepted |
| [0081](0081-automatic-landing.md) | Automatic landing and evidence requests | accepted |
| [0082](0082-resolution-tiers-and-attempts.md) | Resolution tiers and attempt caps | accepted |
| [0083](0083-help-requests.md) | Help requests from agents | accepted |
| [0084](0084-dependent-change-lifecycle.md) | Dependent change lifecycle | accepted |
| [0085](0085-verified-human-presence.md) | Verified human presence: passkeys, pinned by policy, one touch per sign-off | accepted (amended by [0094](0094-the-pinned-web-origin.md)) |
| [0086](0086-reviewing-from-the-web-ui.md) | Reviewing from the web UI: the proposal view's writes and their record | accepted |
| [0087](0087-adopting-only-what-came-from-the-last-snapshot.md) | Adopting only what came from the last snapshot | accepted (amended by [0089](0089-another-clients-undo-keeps-a-workspaces-files.md), [0092](0092-a-stacked-workspace-keeps-the-change-below.md), [0123](0123-reading-back-a-conflicted-check-out-whose-state-was-not-saved.md)) |
| [0088](0088-triage-inbox.md) | The triage inbox: one definition in the daemon, a person's mark, and presence for state that moves silently | accepted (amended by [0091](0091-watching-the-inbox.md) and [0116](0116-overlaps-in-the-inbox.md)) |
| [0089](0089-another-clients-undo-keeps-a-workspaces-files.md) | Another client's undo keeps a workspace's files | accepted (amended by [0090](0090-reefs-import-keeps-the-commits-workspaces-use.md), [0092](0092-a-stacked-workspace-keeps-the-change-below.md)) |
| [0090](0090-reefs-import-keeps-the-commits-workspaces-use.md) | Reef's import of git refs keeps the commits workspaces use | accepted (amended by [0092](0092-a-stacked-workspace-keeps-the-change-below.md)) |
| [0091](0091-watching-the-inbox.md) | Watching the inbox: one board the daemon reads again on a trigger, and a stream of its differences | accepted (amended by [0093](0093-the-desktop-shell-and-raised-items.md) and [0116](0116-overlaps-in-the-inbox.md)) |
| [0092](0092-a-stacked-workspace-keeps-the-change-below.md) | A stacked workspace keeps the change below | accepted (amended by [0117](0117-a-workspaces-base-moves.md)) |
| [0093](0093-the-desktop-shell-and-raised-items.md) | The desktop shell, and the daemon numbering what needs you | accepted |
| [0094](0094-the-pinned-web-origin.md) | The pinned web origin: a name of each run under `reef.localhost`, pinned by its port | accepted |
| [0095](0095-paired-devices.md) | Paired devices: a phone's token that only reads, at one address, from a code typed once | accepted |
| [0096](0096-landing-queue-priority.md) | Landing queue priority: who waits, an additive `[priority]` table, aging without preemption, and the jobs it reaches | accepted |
| [0097](0097-independent-test-authorship.md) | Independent test authorship: code and tests from changes with no author in common | accepted |
| [0098](0098-conflict-backpressure.md) | Conflict backpressure: a change rests on at most `[conflicts] ancestors` unresolved conflicts through Reef | accepted |
| [0099](0099-evidence-transfer-rules.md) | Evidence transfer rules: a kind's verdict on a change's own tree stands on its batch's tree when the change's files are unchanged there | accepted |
| [0100](0100-landing-queue-order-and-web-budget.md) | The landing queue's order from the daemon, and the web budget for the rest of Phase 3 | accepted |
| [0101](0101-audit-and-explain.md) | Audit and explain: jj's annotation at read time, one explanation from Reef's records, and the Audit page | accepted |
| [0102](0102-per-target-evidence.md) | Per-target evidence: a kind's targets are the directories of the judged tree that hold a policy-named marker file, and a whole-check verdict stands for each | accepted |
| [0103](0103-compute-budgets.md) | Compute budgets: the executor time the landing service asks for, capped per proposal, agent and repository by the destination's policy | accepted |
| [0104](0104-conflict-view.md) | The conflict view: one page over R3.25's read, and a person's conflict writes through the web listener | accepted |
| [0105](0105-behavioral-diff-evidence.md) | Behavioral diff evidence: a base tree per job, outcomes parsed from a declared JUnit report, the diff signed in the predicate's behavior and counted only against the evaluation's base | accepted |
| [0106](0106-evidence-across-edits.md) | Evidence and sign-offs across an edit: a change's earlier versions count where its own tree is judged when its diff is unchanged, by the destination's rules | accepted |
| [0107](0107-landed-history-and-web-undo.md) | Landed history, undo and revert in the web UI: the destination's history at the scrubbed operation, an undo with a passkey touch, and a revert that lands under the policy | accepted (amended for #478; see [0118](0118-one-use-web-touches.md)) |
| [0108](0108-test-changes.md) | Test changes: a report over the whole diff, by path and line pattern, computed by the daemon | accepted |
| [0109](0109-file-browser-and-symbol-search.md) | File browser with time axis and symbol search: a Files page over the existing reads at the scrubber's operation, and a prefix search of definitions as a new READ RPC | accepted |
| [0110](0110-agent-scoped-undo.md) | Agent-scoped undo: whose operation it is, a person's undo as approval, and dependents rebased with an undone_operation conflict | accepted |
| [0111](0111-minimal-check-set.md) | Minimal check set: a passing check on a related tree stands for each target the diff cannot reach by path, declared dependency or recorded call; the symbol index only adds, and gates reuse | accepted (amended by [0125](0125-the-selections-lookup-reads-the-judged-trees-versions.md)) |
| [0112](0112-signoff-binds-reviewed-diff.md) | A person's sign-off binds to the diff it was given on | accepted |
| [0113](0113-workspace-map.md) | The workspace map: ADR 0079's overlap read for every active workspace, and the last hour's landings | accepted (amended for #515; see [0116](0116-overlaps-in-the-inbox.md)) |
| [0114](0114-intent-conflict-escalation.md) | Intent conflict escalation: the resolver decides and escalates, which blocks whatever the tier; a person's answer is the go-ahead; Reef's signals advise | accepted |
| [0115](0115-seatbelt-process-mark.md) | A check's Seatbelt sandbox marks its processes | accepted |
| [0116](0116-overlaps-in-the-inbox.md) | Overlaps in the inbox: a pair of active workspaces on the same files as one Watching item, read by the map's own read | accepted |
| [0117](0117-a-workspaces-base-moves.md) | A workspace's base moves: merges follow a head's decision, and a moved workspace is told | accepted |
| [0118](0118-one-use-web-touches.md) | One-use touches for web undo and revert: a challenge the daemon issues, recorded by its digest, taken by one UPDATE | accepted |
| [0119](0119-web-push.md) | Web Push from the raise ledger: one sender over the board, RFC 8291 bodies, and the daemon's first outbound guard | accepted |
| [0120](0120-instruction-webhooks.md) | Instruction webhooks: a runner the operator controls is told of a pending instruction and claims it by id | accepted |
| [0121](0121-the-desktop-shell-on-linux.md) | The desktop shell on Linux | accepted |
| [0122](0122-ws-create-holds-its-lease.md) | `ws create` holds its lease while the program that ran it runs | accepted |
| [0123](0123-reading-back-a-conflicted-check-out-whose-state-was-not-saved.md) | Reading back a conflicted check-out whose state was not saved | accepted (amended by [0124](0124-checking-out-a-conflict-read-back.md)) |
| [0124](0124-checking-out-a-conflict-read-back.md) | Checking out a conflict read back | accepted |
| [0125](0125-the-selections-lookup-reads-the-judged-trees-versions.md) | The selection's reference lookup reads only the judged tree's file versions | accepted |
| [0126](0126-init-local.md) | `reef init --local` sets Reef up for one user | accepted |
| [0127](0127-store-protocol.md) | Store protocol | accepted (amended by [0129](0129-store-server.md)) |
| [0128](0128-reef-object-backend.md) | Reef object backend | accepted (amended by [0131](0131-one-git-id-for-each-commit.md)) |
| [0129](0129-store-server.md) | Store server | accepted |
| [0130](0130-change-ids-on-git-import.md) | Change ids on git import | accepted (amended by [0131](0131-one-git-id-for-each-commit.md)) |
| [0131](0131-one-git-id-for-each-commit.md) | One git id for each commit | accepted |
| [0132](0132-export-to-a-bare-git-repository.md) | Writing a repository out as a bare git repository | accepted |
