# 0097. Independent test authorship

- Status: accepted
- Date: 2026-11-28
- Ticket: R3.24 ([brief](../dev-tickets/phase-3/R3.24-independent-test-authorship.md))

## Context

The [design](../design.md)'s evidence section names the problem: an agent that writes both the code and its tests produces circular evidence, so for designated paths a policy may require tests from another change, or a person's sign-off on test changes. R3.07 ([0061](0061-repository-policy-file.md)) built the policy file and its evaluation but left the stack and test-authorship inputs to this ticket. R3.10 ([0078](0078-stacks.md)) decided that a stack's dependency edges are jj's parent edges, never stored, and handed over the `stack` input: a change and its ancestors not yet on the destination, at most 32.

Nothing in the policy input said who wrote a change other than the one judged, or which other changes land with it. Provenance records (R3.04, [0058](0058-provenance-records.md)) do say who wrote each change, per workspace, and they are the only author Reef has.

## Decision

1. **"A different change" means a different author.** A second change by the same agent is the same circular evidence, so the rule compares changes' provenance: a workspace session (`by = "workspace"`), a workspace or declared client session (`by = "session"`, the default), or one of those or an agent label (`by = "agent"`). Each level includes the one above it. A change with no provenance record is never independent, since Reef cannot say who wrote it. A workspace session alone lets one agent pass by opening a second workspace; the reference harness hooks declare the same client session for every workspace of a harness session (R3.44), which closes that. An agent label alone blocks every local fleet that keeps the default `<user>@<host>` label. The cost of `session`: the subagents of one orchestrating harness session share its client session, so a tests subagent and a code subagent are one author; a repository that runs that pattern writes `by = "workspace"`.
2. **Each entry names its own paths.** `code` and `tests` are globs, and a path in both is a test path, so `code = ["crates/**"]` with `tests = ["crates/*/tests/**"]` reads naturally. `except` removes from both. A global "these are tests" setting would couple this rule to R3.23's view and to other features for no gain.
3. **A table and an input, both.** `[[independent_tests]]` is evaluated in Rust because its result carries data the status, the proposal view and `Reviewed-by` read: the paths at issue, the conflicting changes and the sign-off need. The same rule in CEL is a comprehension over pairs of members and their paths, which the cost bound refuses on a large stack. The `stack` variable is also bound for CEL, as R3.10 promised, so a repository can write other rules over it.
4. **The whole stack being judged, below and above, blocks both members.** At the gate and in `reef policy eval --stack`, the stack from the destination to the head named; in a batch, the change's stack group. Above matters because under the default `checks = "batch"` the batch's tested tree carries the members above, so tests above a change can be the evidence that lands it, and because R3.10's sign-offs reach down. Looking only below would let a code change land on its author's tests. Changes already on the destination are not seen; tests landed first in their own stack, then the code, are two stacks, and reading the destination's recent landings' authors is a follow-up.
5. **A person's sign-off satisfies the rule by default, and `signoff = false` requires independence.** The signers are the entry's `groups`, `identities`, `count`, `presence` and `kinds`, read as `[[signoff]]` reads them, or any person with neither groups nor identities. The sign-off need is in the result, so R3.45's status, R3.31's Accept and R3.16's `Reviewed-by` see it. "Test changes need a person's sign-off" stays R3.07's `[[signoff]]` with the test globs, documented as a recipe; a second way would duplicate it.
6. **One change that touches both is never independent of itself.** It conflicts, and a sign-off (when allowed) or splitting the tests into another change is the way through. A change written by a person is held to the same rule, and the person signs off their own change.

**The `stack` input.** Every change of the stack, bottom first: its id, commit, tree, position, conflict flag, touched paths (sorted, at most 10,000, with `paths_total`), and the distinct workspace sessions, declared client sessions, agent labels, models and key actors of its provenance records, each sorted and empty values left out. The daemon reads it once per stack (`landing::stack_input`) and gives it to every member's evaluation; the evaluator fills the judged change's entry from `change` and `provenance`, sets positions and `size`, cuts each change's paths, and binds it to CEL as `stack`. `EvaluatePolicy` without `stack` fills a one-change stack in the input it reports (`include_input`), while simulation leaves it empty; an empty stack reads as a stack of one. `stack.members` marks the static check's field error, and an attestor set's `when` may not name it (unchanged).

**Bounds.** At most 32 changes, each classified against the entry; the paths classified and the author lists compared are charged to the evaluation's cost total (S-304), past which the rule is `error`, and a shared author is found by a linear merge rather than a scan. The judged change is judged on its own paths (up to 100,000), never on its cut 10,000.

**The surface.** `PolicyRuleKind.POLICY_RULE_KIND_INDEPENDENT_TESTS` is API revision 51 on this branch (the base's 50 plus one; whichever of R3.21, R3.24 and R3.30 merges later renumbers). No migration: nothing is stored, so the schema stays 30.

## Consequences

- An agent that writes both sides is blocked at the gate and in a batch, with a message naming the other change and why the two share an author, or the sign-off it could take. A person's sign-off on a stack's head lands the whole stack.
- A change with no provenance record needs a sign-off in a stack with any other change, which is the safe direction: Reef says it cannot call the change independent.
- `EvaluatePolicy` without `stack` and `reef policy simulate` judge one change, so only the single-change conflict shows there. The documentation says to use `reef policy eval --stack`.
- Inline tests and test helpers outside the globs escape the rule (S-303); paths are what the repository declares.
- R3.23 may reuse the entry's `tests` globs; R3.30 may read `stack.changes[].conflicted`; R3.37 explains a block by the message's change ids and the shared author.

## Alternatives

- **Literally a different change.** One agent passes by splitting its work; that is the circular evidence the design names.
- **The workspace session only.** Verified by the daemon, but one agent with two workspaces passes.
- **The agent label.** Blocks every fleet with the default local label.
- **The identity.** Every local agent shares the person's identity.
- **One global `[tests] paths`.** Couples the rule to R3.23 and to every other feature that wants to know what a test is.
- **Only `tests`, every other path being code.** Distinguishes nothing in a mixed change and makes `except` do all the work.
- **Only the `stack` input with CEL recipes.** Smaller, but the pairs comprehension passes the cost bound on a large stack and gives no sign-off data.
- **Only the table.** R3.10 promised the input, and a repository can write other rules over the stack.
- **Only below the judged change.** Lets a code change land on its author's tests through a batch's tested tree.
- **A `mode = "independent" | "signoff"` key.** Duplicates `[[signoff]]`.
- **Only `[owners]` may sign.** Too strict for a team whose reviewers are not owners.
- **Exempt a change whose records are all `human`.** A person writes code and tests too; they sign off their own change.
