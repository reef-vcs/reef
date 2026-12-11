# Conflicts

A conflict in Reef is jj's: when a merge or a rebase cannot resolve a path, jj records the commit anyway, with the conflict stored in its tree, and nothing blocks. Reef reads that stored conflict as data: every side, the commit each came from, who wrote it, and, on request, the hunks. This page says what a conflict object holds, how much of it to trust, and how to read one. The decisions are [ADR 0065](adr/0065-conflict-objects.md)'s.

Nothing here resolves a conflict. A resolution is a new snapshot, as any other edit: fix the file in a workspace (with or without jj's markers) or write it with `EditFiles`. Who should resolve each conflict is an [assignment](#who-resolves-a-conflict) ([ADR 0068](adr/0068-resolver-assignment.md)); policy tiers and attempt caps were R3.28's, and the web UI's conflict view shows all of it ([below](#in-the-web-ui)).

## What jj stores

A conflicted commit's tree is a merge of *n* sides and *n − 1* bases, in the order side 0, base 0, side 1, base 1, …, side *n − 1*. A rebase that conflicts makes a two-sided conflict: the destination (side 0), the rebased commit's old parent (base 0), and the rebased commit itself (side 1). A merge of two parents is the same shape. A conflicted commit rebased onto a third change, or an octopus merge, makes wider ones.

Each term carries a label that jj writes into conflict markers, such as `kmnopqrs 1a2b3c4d "add the parser" (rebased revision)`: the commit's change id and commit id, shortened, its subject, and its role. Conflicts written before jj had labels, or by other clients, may have none, and any client can write any label.

A commit whose parent is conflicted carries the same conflict until someone resolves it. Reef tells these apart: a file is `inherited` when one of the commit's parents has the same conflict (the same file id) at that path, and a conflict's `introduced` counts the files that are not.

## A conflict object

`reef conflict show -r <rev>` (or `ConflictService.GetConflict`) reads one:

| Field | Means |
| --- | --- |
| `id` | `cfl_` and 32 hex digits: SHA-256 over the change id and each file's id. A describe, or an edit to a path that does not conflict, leaves it; a change to a conflicted path's sides changes it. |
| `kind` | `tree`: jj's stored conflict. `missing_dependency`: an open proposal whose stack holds a change declined or withdrawn at its current commit (R3.11, below). `undone_operation`: a change an undo rebased because it was built on what the undo took back (R3.26, below). |
| `change` | The conflicted commit, as `reef show` prints it. |
| `arity` | The number of sides. |
| `terms` | Every term, in jj's order: `index`, `role` (`side` or `base`), jj's `label` verbatim, `origin` (the label's last parenthesized part, such as `rebase destination`), `source` (below), and for a side, `provenance` (below). |
| `change_provenance` | Who produced the conflicted change itself, summarized as for a side. A merge commit's owner wrote neither parent. |
| `files` | Each conflicted path: its `id` (SHA-256 of the path and its terms with repeated side and base pairs dropped, the same in a child that inherits it), `kind`, `inherited`, each term's value (`type`: `file`, `symlink`, `tree`, `submodule` or `absent`; the object `id`; `executable`), and with `--hunks` its hunks. |
| `files_total`, `introduced` | Conflicted paths in all, and those no parent carries. |
| `too_wide` | More than 64 terms: terms and sources are not reported, and files list paths only. |
| `assignment` | The change's open [assignment](#who-resolves-a-conflict), as it is now (even in a read at an earlier operation); absent when it has none. |

A file's `kind` summarizes its terms: `content` (files everywhere, bits agree), `executable` (only the executable bit differs), `add-add` (no base has it, several sides add it), `modify-delete` (a side deletes it), `type` (a file against a symlink, directory or submodule; a file against a directory is one entry, not one per path below it), `other` (symlinks or submodules against their own kind).

## Where each side came from

jj does not record which commit a term came from; it records only the label. Reef uses the label to propose a commit and the content to decide:

1. **Linked commits**: the conflicted commit's parents, up to 16 earlier commits of its change (found in the operation log, at most 1,000 operations back) and their parents. A commit the term's label names (its commit id prefix resolved in the index, hidden commits included, kept only when the change id prefix matches) is linked when it is one of those or an ancestor of a parent. At most 32 candidates in all.
2. **The check**: a linked candidate is the term's source when its tree holds exactly the term's value at every conflicted path checked (the first 200 in path order), and the term has a value at one of them at least. The term's own label's linked commits are tried first.
3. **`attribution`**: `verified` when a candidate passed the check; `label` when none did and the label names a commit (that commit is the source, as the label declares it); `none` when the label names nothing that resolves.

What `verified` means: a commit related to this one holds this side's content at the conflicted paths. It does not prove that commit was the one merged: a related commit with the same content also matches. A commit only a label names, with no link to the conflicted commit, never verifies, and neither does a side that holds nothing at the conflicted paths (a deletion, or a base both sides add to), since any commit without the files would match it. A `label` source is only what the label's author wrote, and any client can write a label naming any commit (threat model S-127). **Route work on `verified` sources only**: R3.27's resolver assignment does, and only `verified` sides carry provenance.

After a rebase the rebased side's source is the change's own earlier commit, now hidden. It stays readable while jj indexes it; once operation GC has dropped the operations behind it, the side falls back to its label.

## Who wrote each side

For each `verified` side, the daemon reads the [provenance records](provenance.md) of the source's change (its newest 200), checking each again as every provenance read does, and reports (for at most 64 changes a response):

| Field | Means |
| --- | --- |
| `commit_record` | The record of the source commit itself, when the daemon recorded that commit (a workspace snapshot or an edit). A rebase or a describe writes none. |
| `latest_record` | The change's newest record that verifies, recorded at or before the source commit, else its newest that verifies: the agent, identity, task, model and instruction hash behind the side. |
| `sessions` | The sessions that recorded the change, newest first, at most 10, each with its count of this change's records and whether it has ended. |
| `sessions_total`, `records`, `invalid_records` | Sessions among the newest 200 records, records in all, and those of the 200 that do not verify. |

This is who recorded the side's change, not "the author": a change taken over by another session lists both, and a side from a person's git commit, or from a change whose records expired, has no records at all. The design's "task and instruction behind each" side is `latest_record`'s declared task reference and instruction hash; the instruction's text never reaches Reef. Bases have a source but no provenance; `reef provenance list --change <id>` reads theirs.

## Hunks

`reef conflict show --hunks` (`GetConflict` with `hunks`) splits each `content` and `add-add` file the way jj's markers do (line hunks, jj's merge options): the whole file in order, each hunk either resolved (`text`, where every term agrees or only one changed it) or conflicted (each term's `text`, `start_line` and `line_count`, one per term of the file's simplified merge, with `index` the term's index in the commit). Concatenating the resolved hunks and one term's conflicted texts gives that term's file with the other terms' non-conflicting changes applied, which is what jj's markers show for it, and `start_line` counts lines in that rebuilt file, not in the term's own.

A file is not split when a term has a NUL in its first 8,000 bytes (`binary`), or a term is over `max_file_bytes` (1 MiB by default, 16 MiB at most), its terms are over 32 MiB together, its hunks' text would pass 2 MiB, or it alone would pass the response's limit (`too_large`). A page with hunks ends after the file whose hunks pass 2 MiB in all. `reef file read -r <source commit> <path>` reads any term whole.

## Reading conflicts

```sh
reef conflict list                       # conflicted mutable changes: sides, attribution, agents, paths
reef conflict list --introduced          # without the children that only inherit a conflict
reef conflict list -r 'conflicts()'      # any revset
reef conflict show -r <rev>              # one conflict: terms, sources, provenance, per-term values
reef conflict show -r <rev> --hunks      # and each file's hunks, labeled by term
reef conflict show -r <rev> --policy-input > c.json && reef policy check --input c.json
```

`reef status` names `reef conflict show` under a workspace's conflicted paths, and the conflicts assigned to the workspace below them, and a refused proposal or evidence for a conflicted change gives it as its `next`. `--policy-input` prints the conflict as a [policy](policy.md)'s `[[conflicts.rule]]` sees it (the change, every conflicted path, and per side the source's change and the identity and agent of its newest record), so a policy author can test a conflict tier; R3.28 applies tiers.

Through the API, `ListConflicts` reads the conflicted commits of a revset in its log order (`mutable() & conflicts()` by default; `introduced_only` leaves out inherited ones), each with its terms, sources and provenance and its first 20 paths, a page looking at no more than 10,000 commits (so a page may hold none, with a token to go on); `GetConflict` reads one with its files a page at a time (`paths` filters; every page repeats the terms). Both are READ: any caller of the socket, the web listener and the remote listener may use them. A revision without a conflict is `NOT_FOUND` with reason `NOT_CONFLICTED`. MCP has no conflict tools: an agent learns of its assignments from `get_status`, and runs the CLI.

## Missing dependencies

A `missing_dependency` conflict ([ADR 0084](adr/0084-dependent-change-lifecycle.md)) is not in any tree: it says an open proposal cannot land because a change below it in its stack was declined or withdrawn at its current commit. It is derived on every read from the stack and the lifecycle, has no terms or files, and carries `dependency`: the lowest such change, its state, the transition that took it out (who, when and why; the reason is untrusted text), and how to move off it. `reef conflict list` prints these first; `reef conflict show --kind dependency` reads one. Its id changes when the change is declined again after a new proposal, not when a rewrite below moves it. It goes away when the missing change is proposed again, the dependent is moved off it, or the dependent leaves review. Its assignment has kind `dependency` and follows the owner rules below, with no tier and no attempt cap: there are no files for a policy to judge.

## Undone operations

An `undone_operation` conflict ([undo](undo.md)) is not in any tree either: it says the change was built on a commit an undo took back, so it was rebased without what that operation wrote. It is derived on every read from the daemon's record of the undo and its open dependent row, has no terms or files, and carries `undone`: the record (`und_…`), the operation undone and the undo, the change below whose commit was taken back, the dependent's commit before and after, `conflicted`, and who undid it (`actor`, `agent` as untrusted text, `web`, `remote_token_name`) and when. `reef conflict list` puts these after the missing-dependency ones on a list's first page, at most 200; `reef conflict show --kind undone_operation -r <change>` reads one. Its id is a digest of the change and the undo's record, so a later undo of the same change is a new conflict. Its assignment has kind `undone` and follows the owner rules below, with no tier and no attempt cap.

It goes away when its owner proposes the change again (in the same transaction as the proposal), when the undo is undone (`redone`), or when the change is abandoned or lands; GC deletes the rows. Nothing else clears it: `reef conflict list` and the workspace page say so. A proposal it holds reads `amended`, and `reef land` refuses it `PROPOSAL_AMENDED` until its owner proposes it again.

## Who resolves a conflict

A conflict a `reef rebase` introduces is written into the rebased change and assigned like any other: to the session that recorded the change, usually the agent that rebased it ([rebasing](rebasing.md#conflicts)).

Every conflict a change introduces has an **assignment**: the daemon's record of who should resolve it. An agent whose change is conflicted is told so; when that agent has gone, the conflict waits in a **resolver queue** for another agent to claim; a person can step in at any point. The decisions are [ADR 0068](adr/0068-resolver-assignment.md)'s.

### What is assigned

One assignment per conflicted change (and per conflict kind), opened when the change's newest commit in `mutable() & conflicts()` introduces a conflict, that is, has a conflicted file no parent carries. A child that only inherits its parent's conflict has none: resolving the parent lets jj rebase the child clean. The assignment is the change's, not the conflict id's: a partial resolution or a re-rebase changes the conflict id (`conflict_id` follows it, `first_conflict_id` keeps the first) and the assignment stays, with its owner and claims.

### Who owns it

The **later change** is the conflicted one: a rebase that conflicts puts the conflict in the commit it moved, and the snapshot that resolves it is that change's. Its owner, its **originating agent**, comes from the change's [provenance](provenance.md):

1. the newest live session whose records of the change verify;
2. else the newest such session, though it has ended (then the rules below apply at once);
3. else the live session of the one active Reef workspace editing the change;
4. else nobody: the assignment is `unowned`. A workspace that only edited such a change (case 3) hands it back to `unowned` when it ends, not to the queue. Reef never recorded work on the change, so it is most likely a person's (a `jj rebase` in their own checkout), and no resolver is handed it until someone queues, assigns or takes it.

A side's agent never owns the conflicted change: it did not write it.

### When the owner's session ends

A session has ended when its workspace has no live provenance session: the workspace was released (`reef ws release`, the end of `reef ws run`) or reclaimed after its lease and grace (35 minutes after an MCP server or a provider's holder stops, by default). Then:

- **Follow.** If a live session of the same repository, identity and declared client session exists (a harness declares its session id, [provenance](provenance.md)), the assignment moves to it (`followed`): an agent that works in short-lived workspaces keeps its conflict, and sees it in the next workspace's `reef status`.
- **Grace.** Otherwise it waits 5 minutes (`queue_after` says until when), so an agent between two `ws run` calls is followed into its next workspace.
- **Queue.** Then it is `queued` (`owner-ended`), its last owner kept.
- **Return.** While nobody has claimed it, a new live session of that identity and client session gets it back (`returned`): a resumed harness session finds its conflict again.

The client session is declared, not verified, and subagents of one harness session share it, so a conflict can follow to a sibling subagent of the same identity.

### The queue

A repository's resolver queue is its `queued` assignments: those whose owner ended, that a caller queued, or that a claimer released. They are ordered by `priority` (from -100 to 100, 0 by default, higher first; `reef conflict assign --priority`), then by when they entered the queue. A conflict a live agent owns is never in it.

```sh
reef conflict queue                      # the queue, in order
reef conflict claim --next               # a new workspace editing the head's change, claimed for it
reef conflict show -r <change> --hunks   # then resolve and snapshot in that workspace
reef conflict release --reason "..."     # or give it back
```

A **claim** is held by the claiming workspace's provenance session, for as long as it lives: no separate lease, since the workspace already has one. Inside a workspace, `reef conflict claim [ID]` claims for it; outside one, it creates a workspace on the conflicted change first (and, if another resolver wins the race, releases it and tries the next, three times at most). When the claiming workspace ends with the conflict still there, the assignment is followed, waits out its grace, or is queued again, as an owner's is. `--expect <conflict id>` refuses a conflict that changed since it was read.

### People

- `reef conflict assign <id> --to <workspace>` gives it to that workspace's live session; `--queue` puts it in the queue (an `unowned` one too); `--priority N` reorders it. Any caller that can write may do this; each change records who made it.
- `reef conflict take <id>` is a person's takeover: the assignment is `taken` by the daemon's default person identity, survives every session's end, and is resolved however that person likes. It is refused through the remote listener and for a caller that names or declares an agent (the CLI declares `agent` when the environment names a coding agent and no `REEF_AGENT` is set; `--actor human` overrides), and is the one change allowed once an assignment has 1,000 events. `reef conflict release <id>` gives it back to the queue; only the person who took it, so a caller that names or declares an agent is refused (`RELEASE_NEEDS_PERSON`), and `--actor human` overrides.
- An agent that assigns a conflict to a workspace is held to a claim's rules: only a queued conflict.
- From the web UI's [conflict page](#in-the-web-ui) a person takes a conflict over, gives the go-ahead (with more attempts), queues it, or gives back what they took, without a passkey, at the conflict the page showed: a conflict that changed since is refused (`CONFLICT_CHANGED`). The web `queue` moves any open assignment to the resolver queue, as `reef conflict assign --queue` does, not only an unowned one, though the page offers that button only for an unowned conflict. The page cannot assign to a workspace or set a priority (`WEB_ACCESS_DENIED`, rules `assign` and `give_back`). Each event records the page's web UI session (`web`, `by_web_session` in JSON).

### When the conflict goes away

| Close reason | When |
| --- | --- |
| `resolved` | The change's visible commit carries no conflict. `closed_commit_id` is that commit, and `resolved_session_id` the session whose provenance record names it, when the daemon recorded it after the assignment opened and the record verifies (empty when the jj CLI wrote it, or a rebase made the conflict go away). "Resolved" says the conflict is gone, not who fixed it. |
| `inherited` | Every conflicted file is now inherited from a parent, whose own assignment covers it. |
| `abandoned` | The change has no visible commit. |
| `immutable` | The conflicted commit is no longer mutable. |

The same conflict back within 24 hours (an undo of the resolution) reopens the closed assignment, with its history and claims.

### Reading assignments

```sh
reef conflict assignments                # open ones, the queue first
reef conflict assignments --mine         # those your workspace's session owns
reef conflict assignment <id|revision>   # one, with its events
```

Through the API, `ConflictService.ListConflictAssignments` and `GetConflictAssignment` (READ) read them; `ClaimConflict`, `ReleaseConflict` and `AssignConflict` (WRITE) change them. Each change is an event, and an operation of kind `conflict-assignment` announces it: `reef op watch`, `SubscribeOperations` and MCP's `wait_for_operations` see it, filtered by change or by the owner's workspace. Undo refuses these operations; release or assign instead. A `jj undo` in your own checkout right after a `jj rebase` that conflicted may undo the daemon's assignment operation, which changes nothing: use `jj op log` and `jj op revert <id>` to undo the rebase. A wide conflict's id changes at every snapshot of a partial resolution; its assignment records at most one `changed` event a minute. GC deletes a closed assignment, with its events, 30 days after it closed.

## Tiers and attempts

Policy decides how far an agent may go with a conflict on its own ([ADR 0082](adr/0082-resolution-tiers-and-attempts.md)). The `[conflicts]` table of the `reef-policy.toml` at `trunk()` gives each conflict a **tier** and an **attempt cap** ([policy](policy.md#conflict-tiers)):

| Tier | Before resolving | Landing the resolution |
| --- | --- | --- |
| `land` | nothing | the policy's other rules, as for any change |
| `approve` (the default) | nothing | also a person's sign-off on the resolved tree |
| `ask` | a person's go-ahead | also a person's sign-off on the resolved tree |

An escalated conflict waits as `ask` does, whatever its tier, and its resolution needs a person's sign-off whatever the tier ([What to build, or how](#what-to-build-or-how)).

The daemon looks the tier up when an assignment opens, when its conflict id changes, and when the policy at `trunk()` changes, from the conflict's paths and each `verified` side's identity, agent and actor (`reef conflict show --policy-input` prints that input). No policy file gives the defaults, `approve` and 3 attempts. An invalid policy, a `trunk()` that cannot be read, a conflict wider than 10,000 paths, or a lookup that fails, gives `ask`, with the error on the assignment; a failed lookup is tried again a minute later. Under the same policy a conflict that narrows (its resolver fixed the files a strict rule covers first) keeps the strictest tier and the smallest cap it had: the resolver's own progress never lifts a requirement. A new tier never takes a conflict from the resolver working on it: it applies at the next hand-off and when the conflict goes, and only a person, or a new policy at `trunk()`, lets a blocked conflict go on.

### Attempts

An **attempt** is one resolver's turn. It starts when a resolver is handed the conflict: its default owner when the assignment opens or reopens (a resolution undone within 24 hours uses one), a claim, or an assignment to a workspace. The same agent carrying on is the same attempt: a follow to its other session, or its return to a conflict nobody claimed. A resolution that later fails its checks or is declined is ordinary work by then, not a conflict attempt. `attempts` counts them; `attempt_limit` is the cap plus what people granted.

### Blocked: waiting for a person

A conflict that may not start another attempt is `blocked`, with its reason:

- `ask`: its tier is `ask` and no person gave the go-ahead. It is blocked from the start, with the owner it would have gone to kept, so that agent's `reef status` lists it and its `reef here` says `ask`.
- `attempts`: its last attempt ended (the resolver released it, or its session ended past its grace) and the limit is reached. It goes here instead of the queue.

A blocked conflict is out of the queue, an agent's claim or assignment of it is refused (`ASSIGNMENT_BLOCKED`), and `reef here` tells the agent on its change to ask a person and not to edit the conflicted files. Its `next` is a help request about the conflict ([comments](comments.md#help-requests), R3.32), naming the assignment from `Workspace.conflict_assignment_id`:

```sh
reef ask --reason conflict --conflict asg_0123456789abcdef --while-blocked --tried "Nothing: the conflict's policy tier is ask, so I may not attempt it." -m "Both sides rename parse_all"
```

`next` fills `--tried` in for the reason the conflict waits (`Workspace.conflict_block_reason`, `ask` or `attempts`) and ends on `-m`, for the agent's own words. `--while-blocked` refuses the question (`CONFLICT_NOT_BLOCKED`, next `reef here`) if a person let the agent go on after `reef here` ran. Over MCP, `ask_for_help` asks the same way after `get_workspace` returned `ask`.

While the help request is open, or its answer untaken, the step is `await_help`. An answer does not unblock the conflict: only a person's go-ahead or takeover, below, does. Once the agent takes the answer, a conflict still blocked is `ask` again, with that help request in `Workspace.help_request_id` (until the conflict next becomes blocked or changes), and `next` waits for the assignment to change (`reef op watch --kind conflict-assignment --change <change> --count 1 --for 120`) rather than asking again. A go-ahead or takeover, a policy change that unblocks it, or the assignment closing, while the help request is still open, withdraws it (`conflict_unblocked`), so the agent goes on without waiting for an answer. Reef does not stop an agent writing its own workspace: a conflict resolved while blocked closes like any other, and its resolution lands only with a person's sign-off.

A person moves it on:

```sh
reef conflict assignments --state blocked    # what waits for a person, and why
reef conflict allow <id|revision>            # the go-ahead: to its owner if live, else the queue
reef conflict allow <id> --attempts 2        # out of attempts: two more
reef conflict take <id>                      # or take it over
```

The go-ahead is once per conflict and covers its attempts up to the limit; a repository that wants to be asked before every attempt writes `attempts = 1` on its `ask` rule. A person's `reef conflict assign --to` or `--queue` is a go-ahead too, and grants one attempt when none is left. `allow` and `--attempts` are refused to a caller that names or declares an agent, as `take` is, and through the remote listener.

### Resolutions

When an assignment closes `resolved`, the daemon records whether landing the change needs a person's sign-off: `approval`. It does when the resolver is not a person (the resolving session's actor is not `human`, and the conflict was not `taken`, or an agent's session wrote the resolution anyway) and the tier is not `land`, or the conflict was blocked when it was resolved. A resolution written outside Reef (the jj CLI) has no known resolver and is judged by its tier.

A resolution is marked in the proposal flow: `reef proposal list` and `ListProposals` carry each resolution of the change (`ProposalEntry.resolutions`), and `reef proposal show` prints one line per resolution with its tier, attempts, whether it needs a sign-off, and the conflicted commit, which `reef conflict show -r <commit>` still reads for both sides and their provenance. Policy sees them as `change.resolutions`, and the built-in rule `builtin:resolution` blocks a change with a resolution that needs approval until a person's `signoff` is on its tree ([policy](policy.md#built-in-rules)). The gate also counts a resolution the daemon has not recorded yet: a change whose judged commit no longer carries the conflict while its assignment is still open is judged as the close will record it.

A resolution moved into another change (the conflicted change abandoned and its content written anew, or squashed into another change) leaves no record; the new change is ordinary work under the policy's other rules.

## What to build, or how

The sides **disagree on what to build** when no single result gives both sides' tasks what they asked for. They set the same value differently, expect different outcomes from the same test, one removes what the other extends, or they make a user-visible choice differently: an API's shape, a flag, a message, a file format. That is a product decision, and it is a person's.

The sides **differ in how** when one result can keep what both wanted. Both edited the same lines for compatible reasons, renamed, reformatted, or added unrelated code next to each other. That is the resolver's work.

Reef cannot make that judgment: it sees text, not intent. A disagreement about a value matches no line pattern, so the resolver decides, and Reef points ([ADR 0114](adr/0114-intent-conflict-escalation.md)). `reef here`'s resolve step and `reef conflict show` state the test to apply:

```text
what or how  same behavior, different code: resolve it. Different behavior: a person decides, so ask first:
             reef ask --reason intent --conflict asg_0123456789abcdef --tried "<what each side does>" -m "<the choice>"
```

Apply it to each conflicted hunk:

1. Read both sides' descriptions, their `task`, and the instruction text (`reef explain` when a comment matches the hash).
2. Ask whether one result gives both tasks what they asked for. If it does, resolve.
3. If it does not, ask. When unsure, ask: an answer costs a person a minute, and a wrong guess costs a review that may not catch it. That bias is [ADR 0114](adr/0114-intent-conflict-escalation.md)'s choice, not an accident.

**The escalation.** `reef ask --reason intent`, or `ask_for_help` with `reason: "intent"`, writes a help request ([comments](comments.md#help-requests)) and, in the same call, blocks the conflict's assignment with reason `intent`, whatever its tier. Only the resolver may escalate: the change's open assignment must be `ASSIGNED` and owned by the asking workspace, as a release tests it. Anything else is refused before anything is written (`FAILED_PRECONDITION`, reason `NOT_RESOLVER`), and an agent that may not claim it asks with `--reason conflict` instead. The question records the conflict and assignment ids, holds automatic landing as every open help request does, and shows in the inbox and on the conflict page.

The assignment keeps its owner and its tier, so the page still says what policy decided, and counts its escalations. A policy refresh never lifts the block, because a refresh unblocks only a conflict that no longer waits for a person.

**What lets it go on.** Only a person:

- an answer to the question, from the daemon's machine or a paired phone verified within the last ten minutes ([phone](phone.md)): a reply instruction with no agent, or the phone's, which is recorded as the person with its token (R3.40). That one act answers the question and lets the same resolver go on, as the same attempt;
- `reef conflict allow`, which withdraws the unanswered question (`conflict_unblocked`);
- a person's `reef conflict assign --to` or `--queue`;
- `reef conflict take`.

An agent's answer, or one through an unpaired remote token, is delivered as R3.32 delivers any answer and unblocks nothing; the escalating agent then sees `ask` and waits for a person instead of asking again. Withdrawing the question (`reef comment withdraw`), or its seven-day expiry, leaves the conflict blocked: only a person lifts a block. The agent cannot undo its own escalation.

**Landing.** An escalated resolution needs a person's sign-off whatever the tier, because escalating means asking first. `change.resolutions[].escalated` says which resolutions those are, and `builtin:resolution`'s message names the question ([policy](policy.md#built-in-rules)).

**The signals.** `GetConflict` reports two patterns that often mean the sides want different behavior, per file. They are advice, and every surface says so:

- `removal`: a modify/delete file, or a conflicted hunk one side empties while the other changes it. The signal names the removing side, then the changing one.
- `assertions`: in a test, two sides replace or remove the same base assertion with different ones.

They are found by line pattern over the hunks the resolver and the page already read, on conventional test paths (`tests/**`, `*_test.go` and the rest of [policy](policy.md#independent-tests)), plus Rust's inline `#[cfg(test)]` blocks. Nothing is stored. A signal never blocks a conflict, never changes a tier or an attempt, and no signal means only that these two patterns did not fire.

## Building on conflicts

A conflicted commit is a legal parent, so without a limit agents would keep starting work on a pile of conflicts nobody has resolved, and every resolution below would rewrite the work above it. Backpressure stops that ([ADR 0098](adr/0098-conflict-backpressure.md)): a change may rest on at most `[conflicts] ancestors` unresolved conflicts through Reef, from 0 to 32, default 1 even with no policy file, and 0 when the policy at `trunk()` does not load ([policy](policy.md#building-on-conflicts)). One unresolved conflict below a change is allowed; a second needs the policy to allow it.

**What is counted.** A commit in the base's mutable ancestry, the base included, that *introduces* a conflict jj stores: a conflicted path no parent carries with the same file id ([Reading conflicts](#reading-conflicts), R3.25). A change that only inherits a conflict counts nothing, so one conflict under a stack of five counts once, and the change the operation names is never counted: its own conflict is its own work. A branch-mode rebase also counts its own stack below the change, as it is before the rebase. The assignment does not matter: an `unowned`, `assigned`, `queued`, `blocked` or `taken` conflict all count, and a resolved commit stops counting. R3.11's `missing_dependency` conflicts and R3.26's `undone_operation` conflicts are not trees and never count.

**The four operations.** Each is refused when the base brings at least one conflict and the total is more than the limit:

| RPC | Base | Counted |
| --- | --- | --- |
| `CreateWorkspace`, `MoveWorkspace`, `EditFiles` with `new_on` | the revision | `::<base> & mutable()` |
| `RebaseChange`, plan `Move`, branch mode | the destination | `(::<dest> | (<dest>..<rev>)) & mutable() ~ <rev>` |
| `RebaseChange`, plan `Move`, source mode, or `StartOn` | the destination | `::<dest> & mutable()` |
| `RebaseChange`, `UpToDate` | none | nothing |

**Never refused.** Editing an existing change (`change`, or `EditFiles` without `new_on`, and `reef conflict claim`) is how a resolver reaches a conflict. Snapshots never block, and neither do the dependent rebases jj does on them when an amend makes a dependent conflict, as the design says of amends; R3.11's supersede is the daemon's own move of dependents and is not checked either. A default start is a bookmark on `trunk()` except in a repository with none, so it is not checked. And the jj CLI is not held: `jj new` or `jj rebase` can still build on a pile, but such a change cannot land while a parent is conflicted (`builtin:conflicts`), and the next Reef operation that builds on it is refused (S-305).

**The refusal.** `FAILED_PRECONDITION`, kind `Conflict` (CLI exit 5), reason `CONFLICT_ANCESTORS`. Its metadata names the `operation` (`create`, `move`, `edit` or `rebase`), the full `commit_id` of the base, the `count` of unresolved conflicts found (at most 33), the `limit`, the `oldest_change_id`, the first five `change_ids` newest first, and the `policy` (`file`, `default` or `invalid`) and its `policy_commit`. Its hint names the oldest conflict and the `reef ws create --change <id>` that edits it, and its `next` is `reef conflict list --introduced -r <the revset counted>`, so what an agent reads is exactly what was counted. With the limit from an invalid policy, the message says the policy at `trunk()` does not load and why.

A check looks at at most 10,000 commits; a count that stops there and is within the limit is allowed, and logged (S-307). A conflict another agent makes between the check and the write is not counted (S-306), and a policy that cannot decide gives 0, the strictest (S-308). A rebase whose plan fails skips the check, and the write plans again: in a colocated repository a destination ref that only the write's import makes visible is not judged, and the skip is logged at debug level.

## In the web UI

`/repos/<repo>/conflicts/<change>` shows one conflict, with `<change>` a change id in hex or in the reverse hex `reef log` prints. It reads live, and never at an operation: `GetConflictAssignment` has no `at_operation`. A read starts only when the shared operation stream is live, on operations about the change (its commits, its assignment events, its comments) and on undo, one in flight and at least 250 ms apart; there is no poll and nothing in a hidden tab. The page never snapshots a workspace, so its reads record no operation that would ask for another read. `?at=` shows a notice that a conflict is read live and no action buttons.

The page has six parts, in this order:

1. The conflicted change's first description line, its state badge, its change label, and `sides · files (introduced)`; a recorded lifecycle links its proposal.
2. The resolved notice, when it reads a closed assignment's last conflicted commit: the commit, when, that these are the sides as they were, and whether landing the resolution needs a person's sign-off. A commit that was collected says so.
3. Who resolves it: the status sentence, the owner and its workspace, the tier with where policy got it and any error, attempts of the limit and the go-ahead, the queue place, the priority, the action buttons, the command a person can run instead, and each open or answered help request about it, with an answer box.
4. Sides: one card per term in jj's order, with its source, its attribution, and, for a verified side, the agent, model, harness, task, declared instruction hash with the comment's text when `ExplainChanges` matched it, and sessions. A base says it carries no provenance, and the conflicted change itself is a last card.
5. Files: each conflicted path with its kind; a content or add-add file folds the lines every side agrees on and shows each conflicted hunk's text per term, and a file with no hunks (binary, too large, a mode or type conflict) shows each term's value and the `reef file read` for each side. Past 20 files it gives the command for the rest.
6. History, folded: the assignment's events newest first, 20 at a time, each with its move, reason, owner, who made it, whether it came through the web UI, and its note.

A resolved conflict still shows its sides, read at its last conflicted commit, which is what a reviewer of a resolution needs. A `LABEL` side or an unknown one says that nothing checked it and shows jj's label as text; nothing agent-written is rendered as HTML (S-335). A `MISSING_DEPENDENCY` assignment shows what the change waits on and the `reef rebase` that moves it, in place of the sides and files; an `UNDONE_OPERATION` one says who undid what under it, links both operations, and says its owner clears it by proposing the change again.

A person takes it over, gives the go-ahead, allows more attempts, queues an unowned conflict, or gives back a takeover from here: one API call each through the web listener, a person's, at the conflict the page showed, with no passkey. A paired phone shows the page and reads it, with no buttons. A refused write shows the daemon's hint; a conflict that changed since the read says so and the page reads again.

The Conflicts tab, at `/repos/<repo>/conflicts` on a computer, lists the repository's open conflicts in the order the daemon gives them, the resolver queue first, each with its state, queue place, owner, tier, attempts and files, and links each page. It reads live on assignment, undo and describe operations. On a phone the tab is not in the row; the inbox's conflict items, a conflicted change in the smartlog and a workspace whose next step is to resolve or ask each link to the page too.

## Limits

| What | Limit |
| --- | --- |
| Terms reported per conflict | 64 |
| Candidates per conflict | 32, of them 16 predecessors, found within 1,000 operations |
| Labels, source descriptions (first line) | 1 KiB |
| Commits one `ListConflicts` page looks at | 10,000 |
| Changes whose provenance one response reads | 64 |
| Conflicted paths a source is checked at | 200 |
| Files per `GetConflict` page | 200 by default, 1,000 at most |
| Paths per `ListConflicts` entry | 20 |
| Conflicts per `ListConflicts` page | 50 by default, 200 at most |
| Bytes of a term hunks read | 1 MiB by default, 16 MiB at most |
| Hunk text per file, and per `GetConflict` page | 2 MiB |
| Response | 3 MiB |
| Open assignments per repository | 1,000 |
| Events per assignment | 1,000 |
| Grace before an ended owner's conflict is queued | 5 minutes |
| Window in which the same conflict reopens its assignment | 24 hours |
| Closed assignments kept | 30 days; a resolution awaiting a person's sign-off, while its change is visible and not landed |
| Tiers looked up again per look (a changed conflict or policy, or a lookup that failed a minute ago) | 64; new conflicts are always looked up |
| Conflicted paths in a policy input | 10,000; a wider conflict is `ask` |
| Attempts one grant adds | 1 to 20 |
| Unresolved conflicts a change may rest on through Reef | `[conflicts] ancestors`, 0 to 32, default 1 |
| Intent signals | two-sided hunks only; test paths by convention |
| Commits one backpressure check looks at | 10,000; past that, a count within the limit is allowed |
