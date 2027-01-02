# Landing

The landing service puts a proposed change onto its destination, a local bookmark (`main` by default), when the repository's [policy](policy.md) at that bookmark allows it ([ADR 0064](adr/0064-landing-service-local.md)). Nothing lands without a policy: a destination with no `reef-policy.toml`, or one that does not load, lands nothing. Queued changes land in batches, and the required checks run again on the tree they land as ([ADR 0067](adr/0067-batching-and-bisect.md)). What lands is the landed history projection: one commit per change, written as the destination's `[history]` table says ([below](#what-lands-on-the-destination), [ADR 0075](adr/0075-landed-history-projection.md)).

```
reef propose @- -m 'ready'                 # draft -> proposed
reef land @-                               # judged, queued, landed (waits up to 2m)
reef land @- --no-wait                     # returns once queued, or refused
reef land @- --request-id <ID>             # repeat safely: the same id returns the first landing
reef landing list [--outcome OUTCOME]...   # newest first
reef landing list --queue                   # queued, in the order they land
reef landing show [ID|REV] [--policy]      # one landing, its evaluation in full
reef landing batches [--open]              # batches, newest first
reef landing batch [ID|REV]                # one batch: its members and the trees it tested
reef proposal show [REV]                   # what the daemon is doing about a proposal
reef policy eval --stack [-r REV]          # what landing a stack would do now
reef ui                                     # the Landing tab: what is queued, testing and landed
```

Nobody has to run `reef land`: the daemon asks executors for the checks a proposal lacks, and lands it once policy allows when the destination's policy says `[landing] automatic = true` ([below](#automatic-landing), [ADR 0081](adr/0081-automatic-landing.md)).

`reef policy eval` answers beforehand what a landing would decide now: it previews the landing onto `trunk()` (or `--policy-revision`) and shows the policy the same input.

## What happens

1. **The gate.** A change still waiting for checks the daemon asked executors for ([below](#automatic-landing)) is judged once they finish, within the wait. When the wait ends first (at once with `--no-wait`), the gate judges it anyway, so evidence added to its tree since the daemon asked lands it; a change the gate refuses still waits (`LANDING_PENDING`) and nothing is recorded. The change must be proposed, at the commit its proposal recorded (`reef propose` again after an edit). Its destination must be a local bookmark that exists and is not conflicted. The gate previews the landing at the bookmark's head and evaluates the policy there over the recorded commit. Anything but `allow` is a landing with outcome `blocked`; the change stays proposed. A retry with nothing new counts on the same record (`attempts`).
2. **The queue.** A change the gate allows is queued (the `queued` state, recorded by the daemon), and the repository's landing worker lands queued changes one at a time, in priority order ([below](#priority)). At most 1,000 changes are queued per repository.
3. **The batch.** The worker takes queued changes for one destination together (below), judges each again at the bookmark's head (the destination may have moved, and its policy with it), and rebases them one on another onto it. Under `checks = "batch"`, the required checks must also pass on the tree the batch lands as: the executor is asked for whatever evidence that tree lacks.
4. **The landing.** In one operation: rebases the changes onto the head (none for a change already on it), writes each one's description as the destination's `[history]` table says (below), gives every workspace sitting on a landed change a new empty change on top, moves the bookmark to the last landed commit, and records each change `landed`. If something stops a change, it returns to `proposed` with a reason.

The landing judges the commit the proposal recorded, which is where the evidence and sign-offs are: evidence binds to a tree, and a person's sign-off to the diff it was given on ([evidence](evidence.md)). When the destination's policy has `[[transfer]]` rules with `from = "earlier"`, the gate, and a batch's judgment of each member's submitted tree, also read the change's earlier recorded versions, which count when its diff is unchanged since ([policy](policy.md#across-an-edit)); a batch's tested tree does not.

## Repeating a landing request

`reef land` and `reef-client` send `LandChangeRequest.request_id` (R4.01, [ADR 0127](adr/0127-store-protocol.md) decision 14): a client-chosen id of 16 to 64 characters of `[A-Za-z0-9_-]`, or empty. `reef land --request-id <ID>` sends the id given; without it, `reef-client` makes a fresh one per call from 16 random bytes. The id exists so that a caller who retries a landing request (a script using `reef land --request-id`, or an SDK) gets the first answer; `reef-client` itself makes no retry. The daemon keeps, for 24 hours, one `landing_requests` row per (caller, id) with the repository, the workspace and revision as given, the commit the revision resolved to, and the landing the call returned, and prunes each repository's rows older than 24 hours as it writes. The caller is empty on the socket, the token id through the remote listener, and `web:<session id>` through the web UI.

A later call with the same caller and id, the same repository, workspace and revision as given, and an empty `expected_commit_id` or the stored commit, returns that landing and its stack in their current state, with no operation and nothing judged or snapshotted. The revision is compared as given and never resolved again, because `@` names a new working-copy commit once its change lands. Any other reuse is `INVALID_ARGUMENT`, reason `REQUEST_ID_REUSED`; a `request_id` outside the format is `INVALID_ARGUMENT`, metadata `field` `request_id`. Two calls with one caller and id run one after the other. A blocked landing and a change another request had already queued are recorded too, and a row older than 24 hours is replaced by the next call with that key. `LandChange` itself declares no `idempotency_level`, so a client retries it only with a request id.

## Fast-forward, rebase, and what a clean rebase proves

- **Fast-forward**: the bookmark's head is the change's only parent. The landed commit is the change's commit, and the landed tree is the judged one.
- **Rebase**: otherwise the change is rebased onto the head, keeping its change id. A rebase that conflicts writes nothing and refuses with the conflicted paths; rebase it yourself (`reef rebase --onto main`, [rebasing](rebasing.md)), resolve, propose again, and land. A clean rebase lands.
- **Overlap**: the paths both the change and the destination changed since the change's parents. They are in the record and in the policy's input.

A clean rebase is not a test: two changes that merge cleanly can still break each other (one changes a function's signature, the other adds a caller). That is why, under `checks = "batch"` (the default), the required evidence must also pass on the rebased tree (below). A repository can still refuse rebases outright:

```toml
[[rule]]
name = "fast-forward-only"
expr = '!landing.rebased'
message = "rebase onto main and run the checks again"
```

or, for landings that touch nothing the destination changed, `expr = 'landing.overlap_total == 0'`.

## Batches

A **batch** is the queued changes for one destination landed together: `bat_` and 16 hex digits. The worker takes them in priority order ([below](#priority)), up to the policy's `batch_max`, and rebases them as a **chain**: the first onto the destination's head, each next one onto the one before. The chain's tree after each change is a **prefix**; the last is the batch's **head tree**. A change that conflicts with an earlier change of the chain (but not with the destination) waits for the next batch, which judges it against what landed.

```toml
[landing]                 # in reef-policy.toml, at the destination's head
checks = "batch"          # batch (default) | proposal
batch_max = 8             # 1 to 32
batch_wait = "0s"         # wait this long after the oldest was queued for more, up to 10m
alone = ["migrations/**"] # changes touching these land in a batch of their own
```

A change that touches `reef-policy.toml` or `reef-checks.toml` always lands in a batch of its own: changes after it must be judged by the policy it lands, and checked with the checks it declares.

### What is checked on the batch's tree

With `checks = "batch"`, each change is judged twice at landing: its own submitted tree with every rule, as the gate did, and its `[[require]]` rules again over the evidence on the **tested tree**: the head tree, or the prefix bisection lands. Sign-offs, limits, forbidden paths and free rules are about the change and its own tree, and are not judged there.

**The tested tree's evidence counts for every change at or below it.** That is a merge queue's assumption: the trees below the head were not themselves tested, and each landing says which tree was (`reef landing show`: `tested`). Set `batch_max = 1` if every landed tree must be exactly a tested one.

**Evidence transfer** (R3.15, [policy](policy.md#evidence-transfer)): the destination's `[[transfer]]` rules let a member's own verdict for a named kind stand on the tested tree when the member's files, and the rule's `unchanged` files, are the same there. The executor is asked only for what is still missing, so a batch whose members all commute runs only the kinds no rule names. One member that does not commute keeps the job for that kind, and the verdict on the tested tree decides it for every member. `reef landing show` prints `transferred` for a change that took a pair from its submitted tree.

**Per-target kinds** (R3.19, [policy](policy.md#targets)): for a kind in the destination's `[targets]`, the job for the tested tree names each target still missing there, and a target already passed on that tree, by any earlier job, is not run again.

**Reused checks** (R3.18, [policy](policy.md#unaffected-targets), [ADR 0111](adr/0111-minimal-check-set.md)): a `[[transfer]]` rule with `from = "unaffected"` lets a trusted pass on a related tree (the batch's base, its other trials, its members' submitted trees, or the destination's recent heads; at most 8) stand for each target the diff between the trees cannot affect, so the job for the tested tree asks only for the pairs not reused. When the destination's policy has such a rule, the batch writes its trial commit before the first round, so the first round's tested evaluations have a commit to compare. `reef landing show` prints `reused` for a pair taken from another tree, and `reef policy eval` lists each tree offered and its selection.

**Behavioral diffs** (R3.22, [policy](policy.md#the-input)): a `behavioral-diff` job for a proposal's own tree compares it with the change's single parent, and one for the tested tree with the destination's head; each counts only against that base, so a member's own diff transfers to the tested tree (under a `[[transfer]]` rule) only when it is against the destination head's tree. A merge, a change on the root, or a change whose parent's tree is conflicted has no base: the service does not ask for it, and its status is `needs` until it is rebased onto the destination, its parent's conflict is resolved, or the destination's policy asks a person's sign-off for it instead ([policy](policy.md#recipes)).

The worker asks an executor only for what is missing. A tree that already has passing trusted evidence (a fast-forward batch of one lands as its own tree, which passed the gate; a tree tested before) needs no job. Otherwise it writes a **trial commit**, a new change on the destination's head whose tree is the tested tree (`reef: batch bat_… prefix 3 of 3 onto main`), and submits one job per evidence kind on it ([executor protocol](executor-protocol.md)). Trial commits show in the log while their batch is open and are abandoned when it ends; `reef op log --kind batch` lists the operations that wrote them.

With `checks = "proposal"`, only the submitted trees are judged, as before batches: for a repository whose trusted evidence comes from somewhere other than executor jobs, such as a CI system signing with its own `ci` key.

### Bisect

When a required check's newest trusted verdict on the head tree is a failure, the batch searches for the first change that breaks it: it tests the middle prefix, then the middle of whichever half failed, at most ⌈log2 n⌉ more trees (five for 32 changes). The prefix that passed lands; the first change whose prefix failed returns to `proposed` with reason `checks` and the failing evidence; the changes after it stay queued and lead the next batch. Each prefix is judged by its own changes' requirements: a check only a later change requires does not run on an earlier prefix.

A flaky check can blame the wrong change. The newest verdict on a tree wins, so landing that change again (a passing run on the same tree) lands it.

### When no executor answers

A job that ran but gave no verdict (it failed, ran out of time or attempts, or returned only `error` or untrusted evidence) is asked for once more. A job nobody claims within 15 minutes, or a second failure, makes the batch `unavailable`: its tested changes return to `proposed` with reason `unavailable`, which is never the change's fault. `reef land` says whether any executor has claimed a job of the repository in the last day, and how to go on: run one (`reef executor run`), or, if this repository's evidence does not come through executor jobs, set `[landing] checks = "proposal"` in `reef-policy.toml`.

### Moves, departures and restarts

Nothing is locked while checks run. Every few seconds, and whenever a job changes, the batch checks the destination's head and its changes. If the destination moved, or a change was withdrawn, amended or landed some other way, the batch cancels its jobs, abandons its trial commits and forms again (outcome `reformed`): a tree tested before is not tested again. After three batches in a row re-formed because the destination moved, their changes return with reason `busy`. A daemon restart finishes an open batch `interrupted`; the next one reuses its trial commits, jobs and evidence.

| Batch outcome | Means |
| --- | --- |
| `landed` | Every change landed. |
| `split` | A prefix landed (possibly none), the culprit returned with `checks`, the rest stay queued. |
| `unavailable` | No verdict could be had; the tested changes returned with `unavailable`. |
| `reformed` | The destination moved or a change left; the rest form the next batch. |
| `interrupted` | The daemon stopped; the next batch forms from the queue. |
| `busy` | The destination moved under three batches in a row. |

## Priority

A queued change has a **priority**. The worker serves the highest first, so a person's change leads the chain, and a person's landing does not wait for a batch to fill.

```toml
[priority]                # in reef-policy.toml, at the destination's head
human = 100               # 0 to 1,000: what a person's wait adds; default 100

[[priority.rule]]         # every matching rule adds, clamped to ±1,000
paths = ["hotfix/**"]     # optional, with except
when = '!change.description.startsWith("wip")'   # optional, a change condition
add = 50                  # -1,000 to 1,000
```

The number is `human` when a person waits, plus every matching rule's `add`, clamped to ±1,000, plus one point for each whole minute the change has been queued, at most 1,000. A rule that errors adds nothing: priority never admits or blocks anything. With no `[priority]` table and every change an agent's, the order is the age order it was.

**Who waits.** A person waits on a change for one of these reasons, each recorded:

- **request**: a person asked to land it (`reef land` declaring `human`, the default without a coding agent's harness; or the web UI), or a person's `reef land` is waiting for its checks now.
- **proposal**: a person proposed it.
- **signoff**: a person signed it off, with a passing sign-off from a bound person key on its tree, or on a change above it in its stack.

`reef land`, `reef propose` and `reef proposal` (and `reef conflict take`, `allow` and `assign`, `reef comment add` and `answer`, and `reef ask`, #458) declare `agent` when the environment names a coding agent ([provenance](provenance.md), `AI_AGENT`) and no agent name is set, so a harness that sets no `REEF_AGENT` is not read as a person; `--actor human` overrides. MCP's `propose_change` and `land_change` always declare `agent`. What the record holds is declared, never verified (S-295).

**Aging, no preemption.** An agent behind a steady stream of a person's landings waits at most `human` minutes, and behind the strongest rule about 17 hours. A batch that is testing is never cancelled for a higher priority: one batch is in flight per repository, so a person's change waits at most one batch's checks.

**`batch_wait`.** A batch led by a person's change does not wait to fill: it forms at once.

**The jobs.** A landing job's priority is `4,000 + 2 × effective + stage`, where the stage is 1 for a batch's job and 0 for a proposal's. At equal priority a batch's job is claimed first, one point of priority outranks the stage, and every landing job is above a `reef job submit` at its default 0. A person's later `reef land` of a queued change updates the row's `waiting` at once; a person waiting on evidence marks the change so the automatic pass raises its open proposal jobs. A job is never lowered.

**What shows.** `reef landing show` and `reef proposal show` print it: `priority 150 (a person waits: request, proposal; rules 0, 2)`, or `priority 0` when only an agent waits and no rule matched. `reef landing list --queue` lists the queue in the worker's order with each landing's `effective_priority`, the number it orders by now.

## Stacks

A change lands with its stack: the change and its ancestors not yet on the destination, which are jj's parent edges and stored nowhere ([ADR 0078](adr/0078-stacks.md)). At most 32 changes land as one stack (`STACK_TOO_LARGE`).

```
reef propose [REV]             # REV and the changes below it, in one operation (--only: REV alone)
reef land [REV]                # REV's stack, the passing prefix first
```

- **Every change below must be proposed** for the same destination at its visible commit, or already queued; otherwise `reef land` refuses the request and names the change (`NOT_PROPOSED`, `PROPOSAL_AMENDED` or `STACK_DESTINATION_MISMATCH`), and `reef propose` on the head proposes them.
- **The gate judges the changes in order**, each as rebased onto the ones below it. The changes before the first one it refuses are queued, in one operation; that one is `blocked` with its reason, and the changes above it `blocked` with `unlanded_parents`, naming it. A change to `reef-policy.toml` or `reef-checks.toml` lands on its own: at the bottom it is queued and the rest wait for it; above the bottom it is `blocked` with `alone`, after the changes below it are queued.
- **A stack lands in one land operation**, one commit per change. Its queued changes join a batch together, even past `batch_max` when they are the batch's first; a change on an `[landing] alone` path makes the stack a batch of its own. A change returned from a batch (refused when judged again, conflicting with the batch's earlier changes, or the culprit of a bisect) takes the queued changes above it with it, `unlanded_parents`. This is how a stack lands as a prefix when a later change fails.
- **A sign-off on a change accepts the changes below it**: a reviewer reads a stack as one diff, so accepting a prefix is signing off its top change ([policy](policy.md#sign-offs-on-a-stack)).
- **After a prefix lands**, the changes above it were rebased (or summarized) with it. A proposal above whose own diff still applies is carried to its new commit by the daemon (cause `dependency`, [proposals](proposals.md#dependents)); one that conflicts reads `amended` with a conflict to resolve, then `reef propose` the head again, and land it.
- **A change below that was declined or withdrawn** holds the changes above it: `reef land` refuses with `DEPENDENCY_LEFT_REVIEW`, a queued change above it is dequeued with `dependency`, and the `next` moves them off it (`reef rebase <change> --source --onto <below>`).

`reef land` prints a line per change below the head; it exits 0 only when the head landed, which means its whole stack did. MCP agents call `propose_change` and `land_change`, which waits up to two minutes and returns the landing, with `stack`, as a result even when it was refused.

## What lands on the destination

The destination is the published history: what `jj log` and git show, what R3.17 will push and R4.16 export. The working history is the operation log, which keeps every snapshot of every change. The landed history projection decides what each landed change looks like on the destination ([ADR 0075](adr/0075-landed-history-projection.md)):

- **One commit per change**, with its change id and the tree that was judged and tested. A change already is the squash of its working history: every snapshot rewrote the same change, and the change lands as its last commit. A batch lands one commit per change, in chain order, and so does a stack: squashing a stack into one commit is not built, since the history index, bisect and revert all follow change ids ([ADR 0078](adr/0078-stacks.md)).
- **The description, by policy.** The destination's `reef-policy.toml` says how it is written:

```toml
[history]
message = "summary"                # summary | keep; "summary" when the table is there
trailers = ["change", "landing"]   # change | landing | agents | signoffs
```

With no `[history]` table (or `message = "keep"`), a change lands as written: a fast-forward lands the very commit that was proposed, and a rebase only rebases. Under `message = "summary"`:

1. The change's own description is the summary; Reef writes no prose. It is normalized: `\r\n` becomes `\n`, control characters other than newline and tab go, trailing whitespace and leading and trailing blank lines go.
2. Trailers the projection owns are removed from the description's last paragraph (after its title), as git reads trailers: every `Reef-*` key, and `Reviewed-by` when `signoffs` is on. Other trailers, `Signed-off-by` and `Co-Authored-By` among them, stay. Invisible formatting characters (bidirectional overrides, zero-width characters) go with the control characters.
3. The trailers `trailers` names are appended to that block, in this order:

| Set | Writes |
| --- | --- |
| `change` | `Reef-Change: <change id>` (jj's `change-id` header carries it too, where git hosts do not show it) |
| `landing` | `Reef-Landing: lnd_…`, and `Reef-Batch: bat_…` when the batch landed more than one change |
| `agents` | `Reef-Agent: <name>` for each agent of the change's provenance records, at most 5 |
| `signoffs` | `Reviewed-by: <name> <<email>>` for each person whose sign-off the landing's evaluation counted, at most 10 |

A summarized change is a new commit even for a fast-forward (same change, tree and author; the committer is the daemon at landing), and changes on top of it are rebased onto it in the same operation, their trees unchanged. A proposal on top of it reads `amended` and is proposed again.

**A summarized branch needs descriptions.** The built-in rule `builtin:description` blocks a change with no description at the gate (`reef describe <id> -m "<summary>"`). The default trailers are ids only, because the destination is what leaves the machine; `agents` and `signoffs` put names and emails in it. A trailer is a reference into Reef's records, not proof, and a git push carries none of the records. A push to a Reef store, which no command does yet, sends them: see [what a push tells a store](store-protocol.md#what-a-push-tells-a-store).

**Sign-offs (DCO).** The projection never adds `Signed-off-by`: a sign-off certifies the [Developer Certificate of Origin](https://developercertificate.org/) in a person's name, so that person adds it (`reef describe --signoff`). A repository that requires one says so in a rule ([policy recipes](policy.md#recipes)).

**Nothing left to land.** A change whose edits the destination already has would land as an empty commit; it returns to `proposed` with reason `empty` instead, at the gate or from its batch. One whose edits an earlier change of its batch makes stays queued for the next batch, which returns it `empty` once those edits have landed. Withdraw it, or abandon it.

**The working history stays reachable** through the operation log: the land operation records each queued commit as the predecessor of the commit that replaced it, so `reef show <commit> --at-operation <the operation before the land>` and `reef diff --from <queued commit> --to <landed commit>` read the original while GC keeps the operation (`gc.undo_window`, 7 days by default). After that the landing record keeps the queued and landed commits and trees, whether the change was summarized and the `[history]` it landed under; the change keeps its change id, and its provenance and pinned evidence are kept for good.

## Automatic landing

The daemon keeps a status for every proposal, judged again whenever something the gate reads changes: the change, its stack, the evidence on their trees, its provenance, or `reef-policy.toml` on the destination. A destination that only moves on judges nothing again, unless its policy reads `landing` or `batch`. `reef proposal show` and `reef proposal list` print it:

| Status | Means | Next |
| --- | --- | --- |
| `off` | The destination asks executors for nothing (`checks = "proposal"`) and does not land automatically, or has no valid policy. | `reef land` |
| `pending` | Not judged yet. | wait |
| `waiting` | Checks it lacks were asked of executors; the jobs are open. | `reef land` waits for them |
| `ready` | Policy allows it now, and the destination does not land automatically, or it is a revert or in a stack with one (reason `revert`), which only a person lands. | `reef land` |
| `queued` | Queued, by `reef land` or automatically. | `reef landing show` |
| `needs` | Something no job provides blocks it: a sign-off, a failed check, a rule, a conflict, a change of its stack, or a help request its author asked and nobody answered yet (reason `help`, R3.32; the whole stack waits), or a person's touch on a revert (reason `revert`, a missing `signoff` targeted at `revert`). The message says what. | its `next` |
| `no_executor` | Its jobs expired with no executor claiming them. | `reef executor run` |
| `returned` | Its automatic landing came back (`checks`, `conflicted`, ...), and nothing changed since. | its `next` |
| `budget` | A cap of its destination's `[budgets]` is spent and no person raised it for this tree: no new job is asked for it and it does not queue ([compute budgets](#compute-budgets)). | its `next` |

A sign-off a rule still needs (a `[[signoff]]` rule, the owners' on a change to the policy, a resolution's approval) is in a `needs` status's missing list as kind `signoff`, its target the rule's name and its attestors the groups and identities that may sign, and a rule that blocks with nothing to ask for is there as kind `rule`; a `returned` status says `retrying` while the service will queue it again by itself; the triage inbox lists a proposal whose only missing needs are sign-offs as needing a person ([inbox](inbox.md)). Each status other than `off` is also a presence entry of kind `automatic` ([ADR 0088](adr/0088-triage-inbox.md)), replaced when the status's state moves or new evidence lands on its trees and ended when the proposal leaves review (a status first judged `off` is published and ended at once, so the inbox's words for it follow), so a client can wait on it instead of polling: `reef presence watch --kind automatic`.

**Checks are asked for.** Under `[landing] checks = "batch"` (the default), the daemon asks executors for every `[[require]]` pair a proposal lacks on its own tree, one job per kind, by revision, at `4,000 + 2 × effective`, as `reef-landing` ([priority](#priority)); a batch's job adds one. Two proposals on one tree, a batch on the same tree, and `reef job submit` share one job. A pair a `from = "unaffected"` rule reused from a related tree is not missing, so no job asks for it (R3.18, [policy](policy.md#unaffected-targets), [ADR 0111](adr/0111-minimal-check-set.md)); an open job of the same kind whose targets include every pair still needed counts as asked. A job that ends with no verdict is asked for once more; after a second, the pair is for a person (`reef job submit`). At most 32 of these jobs are open per repository, and the destination's `[budgets]` caps the time they spend ([compute budgets](policy.md#compute-budgets)). While no executor answers for a kind (a job of it expired unclaimed, and none has been claimed since), the daemon keeps one job of that kind open in the repository, for the first executor that starts to claim, and the other proposals read `no_executor`. When a proposal is withdrawn or amended, its jobs that no other open proposal or batch needs are cancelled if no executor has claimed them yet.

**Landing with no command.** With `automatic = true` in the destination's `[landing]` table, a proposal the gate allows is queued as `reef land` would queue it, and lands through the same batches and checks. A stack waits while the first change that does not pass is only waiting for its checks, and lands its passing prefix when that change is blocked for good. A landing that comes back is queued again only when the change, its evidence or the policy changes; `busy` is tried again after a minute, up to three times, and `unavailable` once an executor claims a job again.

```toml
[landing]
automatic = true    # default false
```

**The agent is told.** On an automatic destination, when a change comes back for a reason its author can fix (a check failed on its tree, its batch's checks failed with it, it conflicts, it changed after it was proposed, its edits are already there), the daemon writes one instruction ([comments](comments.md)) to the session that proposed it, from a fixed template: what happened, the ids to look at, and what to run. Its author is `reef-landing`. It never quotes a check's output.

## Compute budgets

A destination's `[budgets]` table (R3.20, [ADR 0103](adr/0103-compute-budgets.md)) caps the executor time the landing service asks for: per proposal over its round, and per agent and per repository over the last 24 hours. The daemon measures each job itself, from its claim to its end, and charges it to the proposals it was asked for; a batch's trial is shared equally among the members it tested. [Policy](policy.md#compute-budgets) has the table, the window and the figures.

A spent cap holds **new** work. The proposal's status is `budget`: no new job is asked for it and it does not enter the queue, while jobs already asked for and batches in flight finish. A person raises one tree with `budget` evidence on it:

```sh
reef evidence add --kind budget --result pass --actor human -r <change>
```

Add `--verified` when the destination's `[budgets] presence` asks for a passkey. The raise lifts every cap for that tree and its queue entry, and a new revision needs a new one. A changed `[budgets]` lifts the caps it governs once it lands. `reef policy eval -r <change>` shows the numbers and why it is held.

A spent proposal cap is needs-you-now in the [inbox](inbox.md), since only a person can lift it; an agent's or the repository's is watching and reopens by itself as jobs leave the window. A spent repository cap holds every proposal in the repository until then (S-333). An agent can withdraw and re-propose to start a new round at zero and reset the proposal cap; the agent and repository caps still bind, and a destination that sets only a `proposal` cap is bounded by the jobs already open (S-329).

## The pipeline in the web UI

`reef ui` opens each repository's **Landing** tab, at `/repos/<repo>/landing`, after Activity on a computer and second on a phone. It reads live and shows three sections:

- **In flight**: the open batch as one card, with its badge (`testing` or `bisecting`), the prefix under test, its checks' jobs from the `job` presence entries, the prefixes it has tested, and its members in chain order. A member is `testing` when its position is at or below the open trial's prefix, `passed` when a passing trial already covered it, and `batched` otherwise. When every job has waited a minute with no executor, the card says so and offers `reef executor run`.
- **Queued**: the queued changes in no open batch, in the daemon's order, with each one's priority, who waits and agent. A change whose landing names a finished batch is `requeued`. At most 50 are shown, with a count of the rest. Proposals whose own checks are still being collected are counted here, with a link to the inbox.
- **Recent**: the batches that finished in the last day, newest first, each with its outcome, how many members landed, its message, the operation that wrote it, and each member's result (`landed`, `failed checks`, `requeued`, `returned`, `left`). On a phone this section is folded.

The five words the design's row names are decided from the landing and batch records: **queued** is a queued landing in no open batch, **batched** and **testing** are a member of the open batch above or within the prefix under test, **bisecting** is the open batch's state, and **landed** is a finished batch's member result. Batches are units.

The order is the daemon's, from `ListLandingsRequest.queue_order` and `Landing.effective_priority`, so the page never sorts the queue ([ADR 0100](adr/0100-landing-queue-order-and-web-budget.md)). The page composes `ListLandings`, `ListBatches` and `ListChanges`, reads again on transition, land, batch and undo operations and on a job's claim or end, and polls every 10 s while something is queued or in flight. It adds no stream, so a phone counts the same three per tab ([phone](phone.md)). Every description, agent name and batch message is shown as text, never HTML.

## Outcomes and reasons

| Outcome | Means |
| --- | --- |
| `blocked` | The gate refused it. The change is still proposed. |
| `queued` | Waiting for, or in, the worker. |
| `landed` | The bookmark moved to the landed commit. |
| `dequeued` | Queued, then returned to proposed. |
| `cancelled` | Someone withdrew, declined or superseded it while it was queued, or it landed some other way. |

| Reason | What to do |
| --- | --- |
| `policy` | The evaluation says which rules blocked and what they lack: add the evidence or sign-off, then land again. |
| `conflicted` | Rebase the change onto the destination yourself, resolve, propose again. |
| `unlanded_parents` | A change below it in its stack did not land (the message names it): fix that one, `reef propose` the stack again, land again. |
| `amended` | The change moved since it was proposed: `reef propose` again. |
| `dependency` | A change below it in its stack was declined or withdrawn (the message names it and the `reef rebase` that moves this change off it): move it off, or withdraw it. |
| `destination` | The bookmark is gone or conflicted: fix it, or propose for another with `reef propose --to`. |
| `busy` | The bookmark moved three times while the landing tried: land again. |
| `failed` | An internal error, in `message`. |
| `checks` | A required check failed on the batch's tree with this change and passed without it: fix it, propose again, land again. `reef landing batch` shows the trees and the failed checks. |
| `unavailable` | No executor gave a verdict on the batch's tree: land again, run an executor, or set `[landing] checks = "proposal"` (above). |
| `not_exportable` | Only on a Reef-backend repository: git cannot hold the commit that would land, so the history could not leave for git (the message names the commit, the path or field, and what to do): conflicts, a `<`, `>`, newline or NUL in a name or email, a time before 1970 or a zone over 99:59, a NUL in the message, a commit whose recorded git origin says something else or is of the other git hash, or, among what the commit itself brings in, a path git reads as `.git`, a `.gitmodules` that is not a file, a `.gitattributes` that is a directory or submodule, or a submodule that names no commit. The message gives what to type. Do that, propose again, land again. |
| `empty` | Its edits are already on the destination: withdraw the proposal (`reef proposal withdraw`), or abandon the change. |
| `alone` | It changes a policy file above the bottom of its stack: once the changes below it land, propose it again and land it on its own. |
| `revert` | It reverts landed work and no person's pinned touch is on its own commit ([reverting a landing](#reverting-a-landing)): Accept it in the web UI, or `reef evidence add --kind signoff --result pass --actor human --verified -r <commit>`, then land again. |

`reef land` exits 0 when the change landed (or was queued, with `--no-wait`), 5 when it was blocked or dequeued (reason `LANDING_BLOCKED` or `LANDING_DEQUEUED`, with what to do in `hint`), and 6 when it is still queued as the wait ends (`LANDING_PENDING`).

## Rejected evidence

The policy evaluation is the structured refusal. For every evidence pair a `[[require]]` rule misses, it lists the objects of that kind and target that were on the tree and did not count, and why:

| Why | Means |
| --- | --- |
| `signature_invalid` | The stored object no longer verifies. |
| `error` | The check gave no verdict. |
| `key_unbound`, `key_expired`, `key_revoked`, `key_invalid` | The signing key's status when the daemon witnessed the object. |
| `self` | Signed in the change's own provenance session or by its agent. |
| `presence` | The key's effective presence is below the attestor set's: a `user_verified` key whose passkey the policy does not pin, at the origin of its touch, counts as `none` ([policy](policy.md#pinned-passkeys)). |
| `condition` | An attestor set's `when` was false for it. |
| `untrusted` | No attestor set of the rule accepts its signer. |
| `other_base` | A behavioral diff against another base than the evaluation's: the change's parent at the gate, the destination's head on a batch's tree (R3.22). |

## Pushing landed history

A destination whose policy names a git remote is pushed to the branch of its own name on that remote after each landing ([ADR 0077](adr/0077-pushing-landed-history.md)):

```toml
[landing]          # reef-policy.toml at the destination's head
push = "origin"    # a configured remote's name, never a URL
```

- **When.** After the land operation, by a worker of the daemon's that pushes the destination's head, fast forward only; a batch is one push, and landings during a push go in the next. `reef land` waits, within its own `--wait`, for the push that carries its landing and prints a `push:` line; its exit code is the landing's.
- **What.** Exactly the projection ([What lands on the destination](#what-lands-on-the-destination)): the commits the remote lacks (at most 1,000), never tags, never `--force`. A conflicted commit is refused. Undescribed changes (`builtin:description`) and a default `[identity]` (`IDENTITY_UNSET`) are stopped at the gate, where they can still be fixed: set the daemon's `[identity]` before landing onto a pushing destination, and `reef describe --reset-author` a change written before it was set.
- **Someone else pushed.** Every Reef fetch moves a pushing destination fast forward only: never merged into a conflict that would stop its landings. A batch fetches its destination's branch first, so a pull request merged on the host is landed on. A push the remote rejects fetches and looks again: a remote at the head is up to date, a rewound one is pushed again, one ahead is followed (unless it changes `reef-policy.toml` or `reef-checks.toml`: `REMOTE_POLICY_CHANGED`, a person reviews it), and one with commits the destination lacks while lacking the destination's is **diverged**.
- **Diverged.** Pushing pauses; landings go on locally, and each new landing tries again (the state clears if someone resets the remote). A person chooses: make the remote include the local landings (at the root, `jj rebase -b main -d main@origin --ignore-immutable`, then `reef landing push`), or make `main` the remote's (`jj bookmark set main -r main@origin`, then land the unpushed changes again). Re-landing them automatically is #304.
- **Offline.** A failure that may pass (an unreachable host, a failed push, [a push whose outcome is unknown](publishing.md#what-happened-to-a-push)) retries at 30 seconds, doubling to 15 minutes; failed authentication or a missing git every 15 minutes. Nothing polls, and a restart resumes the schedule. `reef landing push` tries at once.
- **The state.** `reef landing pushes` lists each pushing destination: `pushed`, `pending`, `retrying`, `diverged`, `refused` (a person must act: the reason, hint and next say what) or `disabled` (the daemon's `[publish] enabled` or `landings` is false). `reef here` adds a line when a destination is diverged, refused or failing authentication; `reef daemon status` counts those, and those retrying for over an hour. MCP agents call `push_landed`.
- **jj and git at the root.** A tracked `main@origin` makes jj's own `jj git fetch`, and a plain `git fetch` or an editor's autofetch in a colocated root (imported at the next Reef command that reads git's refs), merge into `main`, which can leave it conflicted and stop its landings. Reef records the remote bookmark untracked unless it already was, and the push worker never imports git's refs itself. Untrack it (`jj bookmark untrack main@origin`), turn off autofetch in the root checkout, and let Reef's fetches follow it.
- **Through the remote listener**, a landing pushes like any other (the policy decides where); `PushLanded` (`reef landing push`) is the daemon's machine's only.

## What a landing keeps

Every attempt is a record: `reef landing show` prints it, with the evaluation in full (and the evaluation on the batch's tested tree), the policy commit, blob and SHA-256, the operations, the batch, the `[history]` it landed under and whether each change was summarized, and who asked. For a landed change, the evidence its satisfied rules used, on its own tree and on the tested tree, is kept until the repository is forgotten, whatever `[evidence] retention` says, and linked to the change; the policy text is kept (`reef landing show --policy`); and the change's provenance records are kept whole. Artifacts that evidence names keep their own retention (`[artifacts] retention`), and read as collected once it passes.

## Workspaces on the landed commit

An agent often proposes `@`. After the landing, that workspace sits on a new empty change on top of the landed commit, so its next edits make a new change rather than amending the destination's head. In a batch this holds for every landed change, not only the last.

## What a landing is not

- **Not undoable.** `reef undo` refuses the queue, return and land operations: others build on the destination at once. Land a revert: `reef revert <commit> --propose`, or **Revert** in the web UI's landed history ([below](#reverting-a-landing)). It refuses a batch's operations too: withdraw a change to take it out of its batch. Nor does an undo of an earlier operation take a landing back: one that made a commit now on the history of `trunk()`'s bookmark or of a bookmark something landed or is queued to land on, locally or on any git remote, or under what a landing left on a destination since renamed, deleted or moved back, is refused (`OPERATION_NOT_UNDOABLE`, metadata `bookmark`) before the undo is written, since reverting it would abandon or rewrite that commit and move the destination. So is one that created such a bookmark or moved it onto a commit that is not under where it was, such as `jj bookmark set main` in a repository that is not colocated with git. A landing someone took back by hand still blocks the undo; the error says the bookmark moved. The web UI's landed history offers **Revert** beside each landing instead.
- **Not a push, unless the destination's policy says so.** The landing moves a local bookmark. With `[landing] push` the destination is pushed to its git remote after the landing, in the background ("Pushing landed history" below); a push failure never undoes or blocks a landing. Without it, git sees the bookmark when the jj CLI next runs, and a team that merges through pull requests publishes each change to a review branch with `reef publish` ([docs/publishing.md](publishing.md)).
- **Not safe from other jj writers.** A `jj` command that moves the bookmark while a landing writes can leave it conflicted; the operation log shows both, and `jj bookmark set` resolves it.

## Reverting a landing

A revert is a new change on the destination's head that takes landed commits out ([ADR 0107](adr/0107-landed-history-and-web-undo.md#reverting-a-landing-pr-2)):

```
reef revert <commit>... [--to main] [--expected-head ID] [--propose] [-m REASON]
```

- **What it is.** One change whose one parent is the destination's head, and whose tree is the head's with each commit's edits taken out, newest first, by the three-way merge jj's revert uses. The commits must be on the destination's first-parent history (its newest 10,000), 1 to 32; `reef revert` resolves each revision to its full commit id and sends a full id as it is, and refuses a revision that is both a bookmark or tag name and a prefix of another commit or change; a merge reverts against its first parent, as `git revert -m 1` does, so a merged pull request comes out whole. It moves no bookmark and no workspace.
- **Its description.** `Revert "<subject>"`, then `This reverts commit <id>.` and `Change <id>, landed by Reef as <landing>.` (or `Change <id>.` for a commit from outside Reef); for several commits, `Revert <n> changes landed together` (`Revert <n> of <m> changes landed together` when only part of the group is named) or `Revert <n> commits`, then one paragraph each. Git tools read the `This reverts commit` line, and a summarized landing keeps it.
- **Proposed, then landed by a person.** `--propose` proposes it for the destination in the same operation, of kind `revert`, which one `reef undo` takes back. The text output names each reverted commit by its short id and subject. A revert can take a security fix out, and reverting the newest landing gives back a tree that already passed, so a revert lands only when a person asks, with their touch on its own commit:
  - The destination's policy judges it as any change: its checks run on the revert's tree, where checks and sign-offs recorded on that tree before still count.
  - Then it also needs a passing `signoff` on its own commit, by a person's passkey-verified key whose passkey the destination's `[passkeys]` pins ([who may land](#who-may-land)). Accept on its proposal page makes one; from a terminal, `reef evidence add --kind signoff --result pass --actor human --verified -r <commit>` asks for the touch. A sign-off made before the revert, on an earlier commit of it, or on a change above it in a stack does not count. Without it the landing is blocked with reason `revert`, and the message says what is missing.
  - The automatic service never lands it: its status is `needs` (reason `revert`, a missing `signoff:revert`, in your inbox) until you touch it, then `ready`, and `reef land` or Accept lands it.
  - A destination that pins no passkey lands no revert until a change adding the pin lands.
  - A revert stays one when it is described, rebased or amended, after an undo and across a daemon restart: the daemon knows it by its change id.
- **Refusals.** Nothing is written when the destination moved since its head was read (`EXPECTED_COMMIT_MISMATCH`; `reef revert` reads it first unless given `--expected-head`), a commit is not on its first-parent history (`NOT_ON_DESTINATION`), the reversing tree conflicts (`REVERT_CONFLICTED`, naming up to 20 paths; its `next` is a workspace on the destination, where an agent reverts and resolves with jj), or the destination no longer has the edits (`REVERT_EMPTY`).
- **From the web UI.** The landed history's pane has **Revert this change**, **Revert the n changes landed together** for a change of a group, and **Revert this commit** for a commit from outside Reef. One touch of one of your passkeys, over a challenge the daemon issues when you click, approves making and proposing that revert at the head the page showed, and is good for that one revert, from this page, for 2 minutes; it is not a sign-off, so landing it takes a second touch, Accept on the proposal page. A revert that conflicts, is empty, or meets a destination that moved is answered before the prompt, so it costs no touch.

## Who may land

On the socket, anyone (one uid is one trust domain, [ADR 0027](adr/0027-trust-boundaries-in-phase-1.md)). Through the remote listener, any `write` token: proposing a change is the request to land it, and the policy decides. Through the web UI, a person, and only a tree a person touched a pinned passkey for: the request is refused with `VERIFIED_SIGNOFF_REQUIRED` unless the tree of the commit asked for carries a passing `signoff` by a person's passkey-verified key whose passkey is live and pinned for them in the destination's `[passkeys]` ([policy](policy.md#pinned-passkeys)), whatever else the policy asks. A destination that pins no passkey takes no landing from the web UI (metadata `missing` is `pin`). A sign-off there counts for the changes below it, as in the policy ([ADR 0086](adr/0086-reviewing-from-the-web-ui.md)). Who asked is recorded on the landing and its transitions.
