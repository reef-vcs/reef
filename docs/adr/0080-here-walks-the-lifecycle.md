# 0080. `reef here` walks the change's lifecycle

- Status: accepted
- Date: 2026-11-18
- Ticket: issue #262 and issue #327 ([brief](../dev-tickets/phase-3/issue-262-here-lifecycle.md))
- Amends: [0025](0025-agent-facing-cli-contract.md), [0031](0031-writes-over-jj-state.md)

## Context

`reef init` gives an agent one instruction: run `reef here` to learn where it is and what to do next. Until this ADR, `here` stopped at getting into a workspace. Its `next` was release, renew, rebase or a divergence listing. The guide named `describe`, `rebase` and `publish` but not `propose`, `land` or `conflict`. So an agent learned how to start work and not how to finish it, although proposals ([0063](0063-change-lifecycle.md)), stacks ([0078](0078-stacks.md)), the landing service ([0064](0064-landing-service-local.md)) and conflict objects all exist. Many agents reach Reef only through MCP or an SDK and never run `reef here`.

Separately, `DescribeChange` never snapshotted (#327). A file written just before `reef describe -m` was missing from the commit the describe named, until the watcher's next snapshot added it to a new commit of the same change.

## Decision

1. **The daemon names the step.** `Workspace.step` (`ChangeStep`) says what a workspace's change needs next to be finished. `Workspace.lifecycle` and `Workspace.conflicted_path_count` give what the step was read from, and `changed_file_count` is filled too. `GetWorkspace` sets them for an active workspace, read at head from the working-copy commit. They stay unset elsewhere and at an operation, as `behind_trunk` does. MCP's `get_workspace`, `reef ws inspect`, the SDKs and the web UI's workspace page all see the same value.
2. **The step table**, first match wins:

   | When | Step |
   | --- | --- |
   | the commit has conflicts | `resolve` |
   | queued | `wait` |
   | proposed, amended since | `propose` |
   | proposed, onto a destination whose policy lands automatically, while the daemon works toward landing it | `wait` |
   | proposed | `land` |
   | declined | `revise` |
   | landed, superseded, or immutable | `done` |
   | nothing changed | `work` |
   | a blank description | `describe` |
   | the repository lands through proposals (draft or withdrawn) | `propose` |
   | otherwise | `publish` |

3. **A repository lands through proposals** when `trunk()`'s tree has `reef-policy.toml` (nothing lands without one), when any change of it has a recorded lifecycle, or when the change's own lifecycle is recorded. Otherwise it is suggested `reef publish`, so a repository that uses Reef only for workspaces is not sent down a path it does not use.
4. **`sync_first`.** `GetWorkspaceRequest.sync_first` syncs through the status index ([0048](0048-status-from-the-watchers-journal.md)) before the read. If nothing changed since the last scan, it takes no snapshot. Otherwise it snapshots only the changed paths. `reef here` and MCP `get_workspace` set it, because a step read from a stale snapshot is wrong exactly when an agent has just written. This amends [0025](0025-agent-facing-cli-contract.md)'s rejection of a snapshotting `here`: the index costs about 2 ms when nothing changed, and records an operation only when there is a write to record.
5. **`reef here` renders.** Health comes first, in the order it had: lost lease, divergence, attention, grace, low disk. Then conflicts (amended by #634, below). Then being behind trunk, but only while a rebase fits the step (not proposed, queued, declined or done). Then a warning disk, as sentences before the step's hint that name the largest idle workspace and the release that frees it when another workspace is idle; the step keeps `next` (amended by #432: a change that needed a description was told only to release another workspace). The step comes last. Missing dependencies come before the warning disk while the step is `work`, absent or unknown to the CLI. At `describe`, `propose` and `revise` they are a sentence after the hint and leave `next` alone, and at the other steps they are left out (amended by #333: a docs-only change was told to install packages and never to describe itself). Its `hint` and `next` per step:
   - `describe`: `reef describe -m`, a prefix like `ws run --`, since the text is the agent's.
   - `propose`: `reef propose`.
   - `land`: `reef land`, which waits for any checks the daemon asked for, then lands it or reports what is missing.
   - `wait`: `reef op watch --kind transition --change <id> --count 1 --for 120`, then `reef here` again. The watch ends at the change's next transition or after two minutes (`reef land`'s default wait), so an agent that follows `next` rereads the step instead of waiting on a transition that never comes. A proposed change's hint says the daemon lands it and that `reef proposal show` says what it waits for.
   - `revise`: `reef proposal show`.
   - `resolve`: `reef conflict show`.
   - `publish`, `done` and `work`: release, or nothing inside `ws run` or a held workspace.
6. **No reviewer's or author's text in the step's advice** (S-216). The step's `hint` sentence and its `next` are built from Reef's own sentences, ids, counts, the round and bookmark names. A decline reason, a description or a comment never enters them. A declined change's `next` is `reef proposal show`, which marks the reason as untrusted. #263's overlap sentence, which may follow, names another change's owner and a shared path; S-216 accepts that.
7. **Brief views** ([0045](0045-brief-json-by-default.md)). `here`'s brief form keeps `id`, `path`, the change id, `changed_file_count`, `step`, `hint` and `next`, and what is set or present (state, flags, conflicted count, disk, push, overlaps). `json::Change` gains `subject`, its description's first line. `status`'s brief view keeps the trunk's and the parents' `subject` instead of their `description`, which a squash-merged pull request makes kilobytes long.
8. **The guide** names the finishing path in its Changes paragraph. Its short part says `reef here` gives the next step to finish. Its budgets rise to 1,900 and 1,850 bytes, from 1,800 and 1,750 ([0071](0071-rebasing-and-following-trunk.md)). The finishing path is what an agent set up by `reef init` most lacked, and `here` carries the per-state detail, so one paragraph is the whole cost. The MCP server's instructions gain one sentence naming `get_workspace`'s `step` and the finishing tools.
9. **A describe of `@` syncs first** (#327). `DescribeChange` snapshots through the status index when its revision uses `@`, as `TransitionChange` and `PublishChange` already did. The rewrite itself still takes no snapshot under its locks ([0031](0031-writes-over-jj-state.md)), since the sync before it covers every write made before the call.

## Consequences

- An agent on any surface can follow a change from the first write to landing by reading `step` (or `here`'s `next`) after each command.
- `GetWorkspace` does one more read job at head: a summary diff of the working copy against its parents, a conflicted-path scan, one tree lookup in `trunk()` and one indexed row check. It runs alongside `behind_trunk` and the overlaps.
- `reef here` may record a snapshot operation, which it never did before.
- The step is for the workspace's own change. `reef propose` and `reef land` take the stack below it themselves ([0078](0078-stacks.md)).
- When the destination's policy lands automatically (R3.45, [0081](0081-automatic-landing.md)), a proposed change reads `wait` while the daemon works toward landing it with no command: its automatic status is `pending`, `waiting` or `queued`. The step reads that status, which records the proposal's destination, commit and whether the destination lands automatically, so `GetWorkspace` evaluates no policy. The status counts only when its destination and commit are the lifecycle's, so one left from an earlier proposal of the change says nothing. Once the service gives up (`needs`, `returned` or `no_executor`: a failed check, evidence it does not ask for under `checks = "proposal"`, a conflict, a returned landing), nothing lands without someone acting, and the step reads `land`: `reef land` reports what is missing. Until the service's first pass over a new proposal (a moment after `reef propose`, or after a daemon start), the step also reads `land`, and `reef land` then waits for the same checks. A status is as fresh as the last pass, which every operation in the repository starts, so a policy that stops landing automatically can read `wait` until that pass ends; the watch's two-minute bound covers it.

## Alternatives considered

- **Compute the step in `reef here` only**, from `GetStatus` and two probes. Rejected by the user: agents on MCP and the SDKs would never learn how to finish.
- **Evaluate the policy for a proposed change** and list the missing evidence in the hint. Rejected: one policy evaluation per `here`, repeating what `reef land` reports.
- **Quote the decline reason in the hint** after "untrusted:". Rejected: `hint` is what an agent reads as advice (S-216).
- **`next` = `reef publish`** for a described change in a repository without proposals. Rejected: pushing to a team's remote is the operator's call, and `next` is something agents run.
- **A "your change landed" step from a landed parent.** Rejected: a workspace created on a trunk head that someone else landed through Reef has the same parent.

## Amendment, 2026-12-21 (#634): a store mismatch yields to a conflict

ADR 0022 decision 6 marks a workspace `store-hash-mismatch` when a mounted store's lockfile changes; after #632 a rebase that leaves the lockfile conflicted sets it too. Decision 5 put attention ahead of conflicts, so `reef here` answered `It needs attention; inspect it before going on.` with `next: reef ws inspect <id>` and hid the conflict advice (`reef conflict show --hunks`) that the agent had to act on, and `ask` lost its "Do not edit the conflicted files" hint the same way.

- **A block that only a store mismatch causes yields to `resolve` and `ask`.** When the attention mark is `store-hash-mismatch` or does not block, and the only other reason it blocks is a store with `verified: false`, `reef here` gives the step's conflict advice and `next` exactly as it does without the mark (a renew or a low disk still comes first); with the step's advice comes one sentence naming each store whose lockfile no longer matches and saying `reef here` gives its next step once the conflict is resolved. It does not promise the mark clears.
- **Every other blocking mark still comes first, unchanged.** Divergence still lists the commits, and `final-snapshot-failed`, any other `Blocks` mark, a `Detailed` mark with no missing stores, and any other step keep `ws inspect` first and today's output byte for byte. Those marks are not caused by the conflict and resolving it does not clear them, while a conflicted lockfile is what the agent must fix first.

## Amendment, 2026-12-21 (#646): a store mismatch at other steps leads to its move and names its builds

Decision 5 and the #634 amendment left a workspace whose only block is a store mismatch at any step other than `resolve` and `ask` with `It needs attention; inspect it before going on.` and `next: reef ws inspect <id>`. `reef ws inspect` then prints "lockfile changed" with no `hint` or `next`, so the agent has nowhere to go.

- **A store mismatch as the only block gives its move.** At every step other than `resolve` and `ask`, when the mark is `store-hash-mismatch` or does not block and the only other reason for the block is a mounted store with `verified: false`, and at least one unverified store is named, `reef here` names each mismatched store and makes `reef ws move <id> --change @`, the move that remounts it, `next`. The hint names each mismatched store's `reef store build <name> --repo <repo> --rev <commit>` for its new lockfile, in store order, as what the move asks for when a build is missing: the move snapshots and either remounts or refuses with `next` the build it needs, and after that build `reef here` gives the move again. The build is named as `reef ws move --change @` names it for the same workspace. `reef store build` succeeds without rebuilding when another workspace already built the lockfile. On an overlay backend (`overlayfs` or `fuse-overlayfs`) the move empties the upper layer, ignored files with it, so it stays only in the hint with the warning that it deletes ignored files and `next` is the step's, as for a missing store (#602, ADR 0022); other backends keep the move as `next`.
- **Every other advice stays as it was.** A `store-hash-mismatch` mark naming no unverified store keeps `ws inspect`. Divergence still lists the commits, every mark that blocks for another reason still sends the workspace to `ws inspect`, a missing store or blocked mount beside the mismatch keeps `ws inspect`, a lease in its grace outside `ws run` keeps `ws inspect`, and `resolve` and `ask` keep the #634 amendment. `reef ws inspect` is unchanged.

## Amendment, 2026-12-22 (#652): a store mismatch in grace renews first

The #646 amendment left a workspace whose lease is in its grace period outside `ws run` and whose only block is a store mismatch with `It needs attention; inspect it before going on.` and `next: reef ws inspect <id>`, the dead end #646 describes, on a workspace about to be reclaimed. The grace is 5 minutes by default (`lease.grace`), only `reef ws renew` extends a lease, and a store build plus a move can take longer than that.

- **A sole store mismatch in grace outside `ws run` renews first.** At every step other than `resolve` and `ask`, when the mark is `store-hash-mismatch` or does not block and the only other reason for the block is a mounted store with `verified: false`, with at least one unverified store named and no missing store or blocked mount beside it, `reef here` gives the grace arm's sentence followed by the sentence naming each mismatched store and that `reef here` gives the move that remounts it once the lease is renewed; `next` is `reef ws renew <id>`, on every backend, overlay included. Once the lease is renewed it is `active` and the #646 amendment's advice applies unchanged: on apfs and copy the move with its builds is `next` and in the hint; on an overlay backend the move stays in the hint with its ignored-file warning and `next` is the step's. This replaces the #646 amendment's "a lease in its grace outside `ws run` keeps `ws inspect`" for these rows.
- **Every other advice stays as it was.** Inside `ws run` the grace is no block, so the #646 amendment applies unchanged. In grace outside `ws run`, a `store-hash-mismatch` mark naming no unverified store, a missing store or blocked mount beside the mismatch, every other blocking mark, and divergence keep `ws inspect` or their own advice; `resolve` and `ask` keep the #634 amendment's path (the grace arm's renew first, then the conflict advice with its sentence naming the stores once the lease is renewed). `reef ws inspect` is unchanged.

## Amendment, 2026-12-23 (#653): a sole store mismatch yields to a low disk and keeps a warn disk's sentence

The #646 amendment sent a workspace whose only block is a store mismatch straight to its move as `next` (or the step's `next` on an overlay backend), because the block short-circuited `advise_with_disk` before the disk advice. With a `low` disk the agent was sent to a move and a store build that the disk floor refuses (`crates/reef-daemon/src/store/build.rs`), instead of releasing the largest idle workspace, and a `warn` disk lost its sentence. A missing store already took the disk first (decision 5), so the two store paths disagreed.

- **A sole store mismatch takes a `low` disk first and a `warn` disk's sentence, as a missing store does.** Outside its lease grace or inside `ws run`, `reef here` gives the `low` disk's advice and `next` (`reef ws release <largest idle>` when another workspace is idle, else `reef ws list`), followed by one sentence naming each mismatched store and saying `reef here` gives the move that remounts it once space is freed, as the #646 and #652 amendments word it. With a `warn` disk it puts the disk's sentence and, when another workspace is idle, the release sentence naming it before the store mismatch's hint, and leaves `next` as it was without a disk. A missing install beside the mismatch does not replace the move. A lease in its grace outside `ws run` still renews first (#652).
- **Every other advice stays as it was.** Divergence still lists the commits, every mark that blocks for another reason still sends the workspace to `ws inspect` ahead of a `low` disk (decision 5 orders attention before low disk), a missing store or blocked mount beside the mismatch keeps `ws inspect`, a `store-hash-mismatch` mark naming no unverified store keeps `ws inspect`, and `resolve` and `ask` keep the #634 amendment. `reef ws inspect` is unchanged.
