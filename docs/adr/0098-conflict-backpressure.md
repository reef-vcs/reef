# 0098. Conflict backpressure

- Status: accepted
- Date: 2026-11-28
- Ticket: R3.30 ([brief](../dev-tickets/phase-3/R3.30-backpressure.md))

## Context

The [design](../design.md)'s Data model, Conflicts says: "Conflicts also carry backpressure: landing refuses a conflicted change, a conflict whose owner's session has ended moves to a resolver queue with a priority, and a change cannot acquire a second unresolved conflict ancestor without policy approval." The gate's `builtin:conflicts` and R3.27's queue ([0068](0068-resolver-assignment.md)) exist; nothing stopped new work piling on conflicts.

A conflicted commit is a legal parent, so an agent can start work on a pile of conflicts nobody has resolved. Every resolution below then rewrites the work above it, and two or more unresolved conflicts under one change mean its content will change twice. Spiked on a scratch repository at R3.30's writing: `jj rebase -s A -d M` makes A and B each introduce a conflict, and `reef ws create --new-on B` and `reef rebase C --onto B` both succeeded and inherited them.

## Decision

1. **An unresolved conflict is a commit that introduces one.** Count jj's stored conflict on the head the operation reads, through R3.25's `introduced` rule: a conflicted path no parent carries with the same file id. A child that only inherits counts nothing, so one conflict under a stack counts one, whatever R3.27's assignment says (`unowned`, `assigned`, `queued`, `blocked` and `taken` all count). Resolved commits stop counting. `missing_dependency` conflicts are not trees and never count.
2. **The rule.** An operation that puts a change on a base is refused when, after it, the change would rest on more unresolved conflicts than the limit, and at least one of them comes from the base: `from_base = conflicts in ::base & mutable()` (the base included), `total = from_base` plus, for a branch-mode rebase only, those in the change's own stack below it (`(base..change) & mutable()`, the change excluded); refused when `from_base > 0 && total > limit`. The change the operation names is never counted: its own conflict is its own work.
3. **The four operations.** `CreateWorkspace`, `MoveWorkspace` and `EditFiles` with `new_on` count `::<base> & mutable()`. `RebaseChange` counts `::<dest> & mutable()`, and a branch-mode `Move` also its own stack. A rebase onto a clean destination, `trunk()` usually, is never refused. Editing an existing change (`change`, or `EditFiles` without `new_on`), snapshots and the dependent rebases jj does on them, R3.11's supersede, every internal create, and the jj CLI are never refused: a snapshot never blocks, as the design says of amends, and editing a conflicted change is the way to resolve it.
4. **The limit is a number in the policy at `trunk()`.** `[conflicts] ancestors`, 0 to 32 (R3.10's stack bound), default 1 even with no policy file, 0 when the policy does not load or its bytes cannot be read (R3.07's fail-closed rule, as R3.28's `ask`). A `trunk()` that does not resolve gives the default, with a warning. It is read only when the base brings a conflict, so an operation on a clean base costs one revset walk and no policy read.
5. **It is a pre-check, not a lock.** The service layer reads the current head and judges before the handler writes, as `CHANGE_QUEUED` does; a conflict another agent makes between the read and the write is not seen (S-306). Nothing in `workspace/`, `reef-lib` or jj's transaction changes.
6. **The refusal.** `FAILED_PRECONDITION`, kind `Conflict` (CLI exit 5), reason `CONFLICT_ANCESTORS`, with metadata `operation`, `commit_id`, `count`, `limit`, `oldest_change_id`, `change_ids`, `policy` and `policy_commit`. Its hint names the oldest conflict and how to edit it, and its `next` is `reef conflict list --introduced -r <the revset counted>`, so what an agent reads is exactly what was counted. The walk stops at 10,000 commits looked at and 33 conflicts found; a count that stopped early and is within the limit is allowed and logged (S-307).
7. **Bounds.** No API revision and no schema: a Rust reason constant, documented in the four RPCs' comments, which the API digest leaves out. ADR 0098, S-305 to S-308.

## Consequences

- Agents learn to resolve conflicts bottom-up: the refusal names the oldest one, and a resolution lets the work above it proceed.
- Three of the four RPCs now snapshot a workspace first with a working-copy start; that snapshot can be the move's final one, and the move reports it. The snapshot is recorded as `explicit`, so the operation log shows `reef: snapshot workspace …` where a move with a working-copy start used to record `reef: move workspace …`, and the manager writes no `move`-kind snapshot because nothing is left to record.
- A refused move or edit with a working-copy start has already recorded the workspace's unrecorded files: the check snapshots before it judges. The conflict refusal also comes before `expected_commit_id`, `dry_run` and `INVALID_EDIT`, so a request that would fail one of those is refused for the conflicts first.
- A `RebaseChange` whose plan fails skips the check, and the write plans again. Most plan failures fail the write too, and the skip is logged at debug level; but in a colocated repository a destination ref that only the write's import makes visible is judged by no check.
- A repository that never opted in has the default 1, so building on two unresolved conflicts is refused everywhere Reef runs, the Reef repository included. Raising the limit is a change to `reef-policy.toml`, which needs its owners' sign-off (`builtin:policy-file`).
- The jj CLI is not held (S-305), and a change that already rests on too many conflicts is told so by the next Reef operation that builds on it, not before.

## Alternatives

- **Only the three creates, not rebases.** An agent could still move its work onto a pile.
- **Also refuse proposing such a change.** It cannot land anyway (`builtin:conflicts`, R3.13), so this only adds a second refusal.
- **Count every conflicted commit, inherited ones too.** One conflict under a stack of five would count five.
- **Count after the rebase, inside jj's transaction.** Exact for conflicts the rebase makes, but it touches the write path supersede shares, and it would refuse rebasing a two-conflict stack onto a clean `trunk()`, leaving no Reef way to update the stack.
- **Count open assignments of kind `tree`.** The rows lag the follower, and a commit Reef never recorded has none until it looks.
- **A person's go-ahead per conflict or per request.** A column on `conflict_assignments`, or a field on four requests: a schema or API revision for a limit a number already expresses. A create has no tree to sign, so a sign-off cannot be the approval.
- **A CEL `when` over the operation and the conflicts below.** Expressive, and it builds on R3.24's `stack` input rather than a parallel one, but the recommended limit is a number, which needs no policy input.
- **No limit without a policy file.** Most repositories would never get backpressure.
