# 0114. Intent conflict escalation: the resolver decides and escalates, which blocks whatever the tier

- Status: accepted
- Date: 2026-12-10
- Ticket: R3.29 ([brief](../dev-tickets/phase-3/R3.29-intent-conflict-escalation.md))
- Builds on: [0082](0082-resolution-tiers-and-attempts.md) (tiers, attempts, the go-ahead and the sign-off), [0083](0083-help-requests.md) (the help request an escalation is), [0104](0104-conflict-view.md) (the page the signals paint)

## Context

The design names the job: "The resolver escalates to asking on its own when the two sides disagree about what to build rather than how, since that is a product decision." The row asked for "heuristics and an agent-facing prompt for detecting that two sides disagree on what to build, escalating to ask-first regardless of policy". R3.28 built ask-first and left this ticket the `tier` column and the `ASK` reason to write beside its own; R3.32 built the way an agent asks a person.

The premise that had to be corrected is "heuristics for detecting". Whether two sides want different behavior is a judgment about meaning. Reef sees text. In the spike that opened the ticket, two workspaces resolved one conflict: one raised `retry_limit` to 5 and the other to 10, in the same function of `src/lib.rs`, and neither side's text matches any pattern. Two patterns did fire on that conflict, a test assertion both sides changed and a modify-delete of a file the other side edited, and the modify-delete is as likely a refactor that moved the code.

## Decision

1. **The resolver decides, and Reef's signals advise.** Reef computes two advisory signals on every `GetConflict`: a side removing what another changes, and two sides replacing the same base assertion differently in a test. It stores neither, never blocks on them, and every surface says they are found by line pattern. The spike's value disagreement shows why a pattern cannot be the judge.
2. **The escalation is the resolver's help request with reason `intent`, and it blocks the assignment whatever the tier.** Only the change's open assignment's owner may ask; `tier::blocked` reads the escalation before the tier (`Block::Intent`), so a `land`, `approve` or allowed `ask` conflict waits alike, and a policy refresh never lifts it because a refresh unblocks only what no longer waits for a person. The assignment keeps its owner and its tier, so the page still shows what policy decided, and counts its escalations.
3. **A person's answer is the go-ahead**, from the daemon's machine: a reply instruction from a caller with actor `human` and no remote token, which is the test `reef conflict allow` already applies. A paired phone whose passkey verified it within the last ten minutes counts too, R3.40's device path, which landed first and which this change reads through `remote::Device.verified`. `allow`, `assign` and `take` remain, and stay refused from a device, so answering is the only way a phone lets a resolver go on. The agent cannot lift its own escalation: withdrawing the question, or its expiry, leaves the block.
4. **The same resolver continuing after the go-ahead is the same attempt.** `starts_attempt` adds no attempt when a blocked row escalated by this session returns to it, applying R3.28's decision that the same agent carrying on is one turn. A go-ahead that lands in the queue starts an attempt at the next claim, as any claim does.
5. **An escalated resolution needs a person's sign-off, and `escalated` is in the policy input.** Escalating means asking first, so the sign-off is where a person checks the resolver built what they decided. `change.resolutions[].escalated` lets a repository route those sign-offs to product owners.
6. **The prompt's bias is to ask when unsure.** An answer costs a person a minute; a wrong guess costs a review that may not catch it.
7. **One inbox item per escalation.** The open question is the item, with its answer box; the blocked assignment is the item once the question is gone, so attention is asked once for one decision.
8. **Rejected**: signals by symbol, from the symbol index, which would add an index read to every `GetConflict`; signals by `task`, since two agents' tasks differ on almost every conflict; signals in the policy input or in the follower, which needs the hunks in every lookup for a tier; a daemon that escalates by itself, which interrupts a person for every refactor that deletes a file another agent touched; and a cap on escalations, which would be a number without a reason. `escalations` is visible on the assignment and in `reef conflict assignment` instead.

## Consequences

- `GetConflict` reports signals per file as kinds and term indexes, never text, so agent words reach no surface as markup. A hunk-level signal exists only when the caller asked for hunks, so a listing carries none.
- Two new rules of behavior for agents: an escalation blocks what its tier allowed, and its answer is the go-ahead. `reef here` and `reef conflict show` carry the test in the words the agent already reads, so `reef guide` and the MCP instructions take no new bytes.
- A blocked resolver that escalated sees `ask` naming its own question, and `next` waits for the assignment to change rather than suggesting the same question again.
- A race exists and is handled: a person may take the conflict between the question's write and the assignment's, so the escalation changes nothing and the question stays open as an ordinary one. The caller sees which case it got in `CreateCommentResponse.assignment`.
- The inbox, the conflict page and `reef conflict assignment` show the escalation, its count, and who answered, so over-escalation is visible even though nothing caps it.

## Alternatives

- **The daemon escalates when a signal fires** (decision 1 (a)). It catches an agent that never asks, and interrupts a person for every refactor that deletes a file another agent touched; the follower would also read hunks for every conflict it looks up.
- **No signals, only the prompt** (decision 1 (b)). Saves the signal module and its fields, and loses the pointers to the hunks where a disagreement most often hides.
- **R3.28's rule unchanged for answers** (decision 2 (a)): the answer resumes the agent and only `allow` unblocks, which takes two acts and leaves a resolver waiting when a person forgets the second.
- **The policy tier decides what landing an escalated resolution needs** (decision 3, alternative). A `land` conflict would land with no review, and nobody would check that the resolver followed the decision.
- **A new RPC for the escalation.** The question has to reach a person, be answered, and route the answer back to the asking session, which R3.32 already does, with the inbox, the page and an MCP tool.
