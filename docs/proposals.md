# Proposals and the change lifecycle

A proposal is a change put forward for main. It is not a separate object: it is the change in its proposed state, named by its change id ([design](design.md#data-model), [ADR 0063](adr/0063-change-lifecycle.md)). This page says what the states are, who moves a change between them, and how an agent follows its own proposal.

## The states

| State | Means |
| --- | --- |
| `draft` | Not put forward. Every change starts here, and has no record until it is proposed. |
| `proposed` | Put forward for its destination (a bookmark, `main` by default), waiting on review, evidence, or the landing service. |
| `queued` | Taken by the [landing service](landing.md), which lands the commit it recorded. |
| `landed` | On its destination. Final. |
| `declined` | A reviewer said no. It can be proposed again. |
| `withdrawn` | Its proposer took it back. It can be proposed again. |
| `superseded` | Replaced by another change, which the record names. Final. |

A change Reef never recorded reads `draft`, or `landed` when it is already immutable (on `trunk()` or under a tag), with `recorded: false`: most of a repository's history landed before Reef.

Testing, batching and bisecting are what the landing pipeline does to a queued change ([batches](landing.md#batches), R3.14): a queued change's batch (`reef landing batch`) says where it is, not its lifecycle state. Accepting a proposal is not a state either: a reviewer signs a `signoff` evidence object on the change's tree (`reef evidence add --kind signoff --result pass --actor human`), and the [policy](policy.md) counts it.

## Moving a change

```
reef propose [REV] [-m TEXT] [--to BOOKMARK]       # draft, withdrawn or declined -> proposed, with its stack
reef proposal withdraw [REV] [-m TEXT] [--stack]   # proposed or queued -> withdrawn
reef proposal decline REV [-m TEXT] [--stack]      # proposed or queued -> declined
reef proposal supersede REV --by REV [-m TEXT]     # proposed or queued -> superseded
reef proposal list [--state STATE]...              # proposed and queued, newest first
reef proposal show [REV]                           # the state and every transition
```

`REV` is `@` by default where it is optional; `@` is snapshotted first, so a proposal of `@` includes what is on disk. Each command takes `--expected-state` and `--expected-commit` to refuse if the change moved since you read it.

- **Rounds.** Proposing a withdrawn or declined change opens a new round of the same proposal: same change id, `round` one more than any before (rounds never repeat, even after an undo back to draft). Comments and history stay with the change. The round belongs to whoever opened it; updating its commit does not change that.
- **Amending a proposal** keeps it proposed. Reads show `amended` while the change's commit is not the one recorded; `reef propose` again records the new commit, which is how an agent says "ready again" after addressing review. Evidence and sign-offs are on trees, so an amendment does not inherit the old tree's, unless the destination's policy carries them across an unchanged diff ([policy](policy.md#across-an-edit)).
- **Stacks.** `reef propose` proposes the change and every change below it not yet on the destination and not yet proposed at its commit, in one operation, for one destination ([ADR 0078](adr/0078-stacks.md)); `--only` proposes the change alone. `withdraw` and `decline` with `--stack` take every change below it in review too. A change below that cannot be proposed (empty, conflicted, divergent, landed) refuses the whole request and is named. `reef proposal show` lists the changes below it with their states. One `reef undo` of the operation reverts every change's transition.
- **Nothing to do.** A transition to the state a change is in, with nothing different, records nothing and succeeds, so a retry is safe.
- **What cannot be proposed**: an immutable change (it has landed), a change on a landing destination other than the trunk, or a stack with one below it (#479), an empty one (a workspace's `@` is often a fresh empty change: you may mean `@-`), a conflicted one, or one commit of a divergent change.
- **Abandoning** a proposed or queued change is refused until it is withdrawn.
- **A change with no visible commit** (abandoned with the jj CLI, or by undoing the operation that made it) still leaves review: `reef proposal withdraw <change id>` (or decline, or supersede) names it by its change id and records its last commit. It cannot be proposed again until it has a commit.

## Landing

`reef land` asks the [landing service](landing.md) to land a proposal: it is judged with the policy at its destination, queued if the policy allows it, and landed onto the bookmark, recording `queued` and `landed` (cause `landing`), or returned to `proposed` with a reason. A proposal can also land the way it did before Reef (`jj git push`, a merge on the git host and a fetch, `jj bookmark set main`): when the daemon next loads the repository (after a request, a snapshot, or a subscription's poll) and finds one of a proposed or queued change's commits on `trunk()`, it records the change as `landed`, with cause `observed` and actor `daemon`. A withdrawn, declined or superseded change landed by hand keeps its state. A workspace on a commit that landed gets a new empty change on it, in the operation that records the landing, so its next edit never amends what landed ([rebasing](rebasing.md#a-workspace-whose-change-has-landed)). A `reef rebase` of a proposed change records no transition; the proposal reads amended until it is proposed again, and a queued change cannot be rebased. That record cannot be undone; move the bookmark back instead. A git host that squashes or rebases on merge writes new commits with new change ids, which Reef cannot follow yet (R3.17); withdraw or supersede such a proposal.

## Who may move a change

Every transition records who performed it: the `reef-agent` name (`--agent` or `REEF_AGENT`), the actor, the operator identity, the workspace's provenance session when you name a workspace, and the remote token when the call came through the remote listener.

- **On the socket**, everyone is the same user ([ADR 0027](adr/0027-trust-boundaries-in-phase-1.md)): any caller may perform any of the four transitions. The actor is what the caller declares with `--actor`, by default `agent` when an agent name is set or the environment names a coding agent ([R3.44](provenance.md)'s harness table, `AI_AGENT`; MCP always), and `human` otherwise. It is recorded, not verified.
- **Through the remote listener**, any `write` token proposes a draft; only the token that proposed a change proposes it again, withdraws it or supersedes it; and no token declines, since the daemon cannot tell a remote human. A paired phone verified with its passkey within the last 10 minutes declines as a person (R3.40), at the commit its page showed, recorded as `human` with its token. A token undoes only the operations it recorded, or that were recorded for a workspace it created (R3.26, `OPERATION_NOT_OWNED` otherwise). A remote actor is `agent`, but a verified phone's.
- **Through the web UI** (R3.31), a person declines a proposal at the commit the page showed, and nothing else: a page cannot propose, withdraw or supersede (`WEB_ACCESS_DENIED`, rule `decline`). The transition records the page's web UI session (`ChangeTransition.web`, `web_session` in JSON) where a remote call records its token.
- **`queued` and `landed`** are recorded only by the daemon.

Reasons are untrusted text: up to 4 KiB, with no control characters but newline and tab. An agent reading a decline reason is reading data someone wrote, not an instruction; R3.12's instructions are a separate, marked object.

## Following a proposal

After `reef propose`, the daemon asks executors for the checks the change lacks and, where the destination's policy says `[landing] automatic = true`, lands it once policy allows ([landing](landing.md#automatic-landing)). `reef proposal show` prints what it is doing (`automatic: waiting test`, the jobs, and the command to run next), `reef proposal list` has an `AUTOMATIC` column, and `reef land` waits for the checks and lands.

`reef here` names what a workspace's change needs next, and `GetWorkspace` returns it as `Workspace.step` ([ADR 0080](adr/0080-here-walks-the-lifecycle.md)): `describe` it, `propose` it, `land` it, `wait` while it is queued or while the daemon works toward landing it automatically, `revise` it after a decline, `resolve` its conflicts, `ask` a person when its conflict waits for one ([conflicts](conflicts.md#blocked-waiting-for-a-person), R3.28), `publish` it where nothing lands through proposals, or `done`. `ask`'s next is a help request about the conflict, `reef ask --reason conflict --conflict <asg_…> --while-blocked --tried <why it waits> -m`, naming the assignment (`Workspace.conflict_assignment_id`). While the change has an open help request, or an answer no session took yet, the step is `await_help`, ahead of every step but `done`, `ask` included: wait for the answer with `reef comment next --wait 10m` ([comments](comments.md#help-requests), R3.32). Once the answer is taken, a conflict still blocked is `ask` again: only a person's `reef conflict allow` lets the agent resolve it, so `next` waits for the assignment to change instead of asking again. An allow or takeover while the help request is open withdraws it. A repository lands through proposals when `trunk()` has a `reef-policy.toml` or any change of it was ever proposed.

A change that resolved a conflict carries the resolution on its proposal (`ProposalEntry.resolutions`, and a `resolves` line in `reef proposal show`): its tier, attempts, whether landing it needs a person's sign-off, and the conflicted commit, whose sides `reef conflict show -r <commit>` reads ([conflicts](conflicts.md#resolutions)).

Every transition is an operation of kind `transition` in the operation log, with the transition in `Operation.transitions`. An agent waits for its proposal's fate without polling:

```
reef op watch --kind transition --change <change-id> --follow
```

or, over MCP, `wait_for_operations` with kind `transition` and the change. Kind `transition` also keeps an undo of a transition (kind `undo`), so a reviewer undoing a decline is seen too. `reef proposal show` prints the full history, which outlives GC: the rows keep each transition after GC drops its operation (`operation_collected`).

## Dependents

A proposal depends on the changes below it in its stack: its ancestors not on its destination, read from jj's parent edges ([ADR 0078](adr/0078-stacks.md)). `ProposalEntry.dependencies` lists them bottom first, each with its lifecycle, and `reef proposal show` prints them as `below`. What happens to a dependent when a change below it moves ([ADR 0084](adr/0084-dependent-change-lifecycle.md)):

- **Amended, described or landed.** jj rebases the dependent in the same operation and keeps its change id. Its workspace follows: an idle one checks the new files out, and a busy one carries its unsnapshotted edits onto the rebased commit, in the same change. That holds when the change below is snapshotted again while the dependent's own snapshot runs: the edits are merged onto the rebased commit, with jj's conflict and markers on disk where both changed the same lines. If the dependent's own diff and description are what was proposed and it has no conflict, the daemon **carries** its proposal: a `proposed → proposed` transition at the new commit, with cause `dependency`, naming the change below and whether it was `amended` or `landed` (`reef proposal show` prints `(carried: change … amended)`). Evidence binds to trees and sign-offs to diffs, and neither follows unless the destination's policy carries it ([policy](policy.md#across-an-edit)); under `checks = "batch"` the daemon asks for the new tree's checks. If the dependent no longer applies, it keeps its proposal, reads `amended`, carries jj's conflict (a `tree` conflict assigned to its owner, [conflicts.md](conflicts.md)), and the session that proposed it gets an instruction to resolve it and propose again.
- **Declined or withdrawn.** The dependent stays proposed but cannot land: `reef land` refuses it with `DEPENDENCY_LEFT_REVIEW` and a queued one is dequeued with reason `dependency`. It has a `missing_dependency` conflict and an assignment of kind `dependency` for its owner (or the resolver queue, once the owner's session has ended). The session that proposed it gets an instruction, and `reef here` says `dependency`. Each names the command that moves it off the missing change: `reef rebase <change above it> --source --onto <the change below it, or the destination>`. Reef never moves it by itself. A stack proposal refuses a member declined or withdrawn at its current commit (`MEMBER_LEFT_REVIEW`): revise it, or propose it alone with `--only` to put it back on purpose.
- **Superseded.** `reef proposal supersede` moves the superseded change's dependents onto the superseding change in the same operation, with their workspaces. Those that still apply are carried with event `superseded`, naming the superseding change; one that conflicts there keeps its proposal with the conflict. The output lists each. `reef undo` of that operation moves them back and reverts the supersede, in one operation; a carried dependent then reads amended until it is proposed again.

A change's own `reef rebase` onto another base is never carried: propose it again to state the new base ([ADR 0071](adr/0071-rebasing-and-following-trunk.md)).

## Reviewing in the web UI

The web UI's [inbox](inbox.md), on its home page and each repository's Inbox tab, lists open proposals: one waiting on a person's sign-off, or returned by a landing, under "needs you now", the rest under "watching", each held in place while you read, with new ones behind a count. A proposal's page ([ADR 0086](adr/0086-reviewing-from-the-web-ui.md)) reads in the order a review needs:

1. **Intent.** The description, the provenance the agent declared (task, model, harness), and the changes below it with their states, each linking to its own page. A change below that was declined or withdrawn holds the proposal, and the page says which.
2. **Evidence.** The destination policy's verdict over the stack, each rule and what it still needs, and every evidence object on the tree: who signed it, and whether a person's passkey verified it and the policy pins that passkey. A stack the gate stops below the change shows the change that stops it. For each earlier version of the proposal, the section says whether its sign-offs and checks count here and why: rebased or carried with the same diff, or amended at a path ([policy](policy.md#across-an-edit)). A behavioral diff shows its outcome changes under its row: what newly fails, what was removed or skipped, what newly passes and what was added, against which tree. A diff against any tree but the change's parent's says that policy does not count it ([evidence](evidence.md)). Reused checks show there too: for each related tree, which targets a `[[transfer]] from = "unaffected"` rule runs and why, and under **Reused checks**, which pairs came from that tree under which rule. A diagnostic about `[transfer.uses]`, whether a dependency the table leaves out or a run here that contradicts a reuse, shows as a notice ([policy](policy.md#unaffected-targets)).
3. **Tests.** The test files the change adds, changes, renames or deletes, by Reef's conventions and the destination policy's `[[independent_tests]]` globs, and Rust files' `#[cfg(test)]` regions; first, the assertions its removed lines held and the skips and `.only` focuses it added, found by pattern ([ADR 0108](adr/0108-test-changes.md)).
4. **What changed.** The definitions each file adds, changes, removes or moves, nested in the definitions around them, most changed files first. **Show lines** expands one definition to its lines and call sites; a file the symbol index cannot read expands to its hunks.
5. **Comments**, and the history of its transitions.

`reef diff -r <change> --tests` prints the same report for an agent.

**Accept** signs off the tree on the page with one passkey touch ([identity](identity.md#approving-a-sign-off)), then asks to land that commit, with the changes below it: the page says whether it was queued, landed, blocked by the gate, or waits for its checks. **Decline** asks for a reason, which the agent reads as its next instruction, and declines the commit on the page; for a stack, it can decline the changes below too. **Comment** writes a note, or an instruction whose estimate the page shows before you confirm it; a help request on the change has an Answer box. A line number in an expanded hunk anchors a comment to that line. When the agent amends the proposal while the page is open, the page says so, and Accept and Decline wait until you move to the new version.

Through the web UI, the daemon lands only a tree a person touched a pinned passkey for: `LandChange` from a page is refused with `VERIFIED_SIGNOFF_REQUIRED` unless a passing `signoff` is on the tree of the commit it asks for, by a person's key that a passkey approved, where that passkey is still live and the destination's `reef-policy.toml` pins it, at the address the touch ran at, for that person in `[passkeys]` ([policy](policy.md#pinned-passkeys)). This holds whatever else the policy asks. Accept makes that sign-off first, so with your passkey pinned it lands as before. A leaked session URL or a script in the page can add a passkey of its own to an identity that has none, and sign off with it, but it cannot pin it: the pin is a line in the destination's tree, and changing that tree takes a landing. A passkey removed or reset after the touch no longer counts. A sign-off on a change counts for the changes below it, so Accept on a stack member lands the members below it. The socket and the remote listener need no touch: the policy decides there.

To land from the web UI, pin your passkey on the destination once: `reef identity passkey list` (or the Passkeys page's **Confirm a passkey to pin**) prints the `[passkeys]` line; add it to `reef-policy.toml` and land that change from a terminal. A destination with no `reef-policy.toml`, or one that does not load, lands nothing from a terminal either: commit its policy, with the line, by hand ([policy](policy.md#where-the-policy-comes-from)). Until then, Accept signs off and then says what the destination lacks; the refusal's metadata `missing` is `pin` (with `policy` `no_pins`, `no_policy` or `invalid_policy`), `touch`, `pinned_touch` (touched, but with a passkey the destination does not pin, or one removed since) or `pinned_origin` (a pinned, live passkey touched, at a web address the destination does not pin it at, named in `origin`: you moved Reef's port, or a page that is not Reef's asked for the touch). Where the destination's policy loads, `reef land <commit>` from a terminal lands it without a touch. After `reef identity passkey reset IDENTITY`, the old pin is dead for good: a reset passkey's key is never registered again, so register a new passkey and pin its line instead.

## Undo

`reef undo <op>` of a transition reverts it when it is still the change's latest transition, recording the inverse with cause `undo`; undoing a first proposal returns the change to `draft`, and the proposal's owner is restored with its state. Undo later transitions first. An observed landing is not undoable, and neither is a transition whose undo would put a change back in the landing queue (only the landing service queues). An agent undoes only operations recorded for its workspace, or for its later workspace with the same identity and declared client session; a person undoes any, from the web UI's activity feed with one passkey touch ([docs/explain.md](explain.md#history-in-the-web-ui)) or at a terminal, and that undo is the approval for a foreign one ([undo](undo.md)). An undo of a transition another change was built on does not touch that change's proposal: a proposed dependent is not carried, reads `amended` and cannot land until its owner proposes it again, which clears the `undone_operation` conflict the undo attached (same section).

## What later tickets add

R3.11 carries the proposals of a stack's changes across a rewrite of the ones below, and returns dependents of a declined or withdrawn change to their owners and rebases dependents of a superseded one (see "Dependents" above); R3.12 attaches comments by change and round; R3.13 records `queued`, `landed` and the return to `proposed` with cause `landing`, and adds the state to the policy input; R3.31 shows them in the web UI (see "Reviewing in the web UI"), and the inbox lists them (R3.33); R4.07 publishes them to a store.
