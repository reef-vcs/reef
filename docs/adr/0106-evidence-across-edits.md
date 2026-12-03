# 0106. Evidence and sign-offs across an edit

- Status: accepted
- Date: 2026-12-03
- Ticket: R3.48 ([brief](../dev-tickets/phase-3/R3.48-evidence-across-edits.md))

## Context

Every piece of evidence and every sign-off binds to one tree (R3.01, R3.07). When a proposed change is edited, its tree changes, and everything on the old tree stops counting. There are three kinds of edit:

- **Rebased.** The destination moved, the agent ran `reef rebase` and `reef propose` again. Its own diff is what the reviewer accepted, yet the reviewer must sign off again and the automatic service asks executors for every check again.
- **Carried.** A change below it was amended, and R3.11 rebased it and carried its proposal (cause `dependency`). The dependent's author did nothing, and its sign-off is gone.
- **Amended.** The agent changed its own diff after review. Dropping a sign-off is right here, since the person did not read the new lines. A check whose verdict cannot depend on what changed (a test suite and an edit to Markdown) may be kept if the owners say so.

R3.15 ([ADR 0099](0099-evidence-transfer-rules.md)) built `[[transfer]]` for a batch's tested tree and left a change's earlier trees to this ticket, with the same table shape and the same record. The gate refuses a proposal whose visible commit is not the recorded one (`PROPOSAL_AMENDED`), so a change is only ever judged at a commit its proposal recorded, and its earlier versions are the earlier commits its round recorded. `lifecycle_transitions` already holds them; GC never deletes a row.

## Decision

1. **A source key on `[[transfer]]`.** `from = "earlier"` makes a rule about the change's earlier versions; `from = "submitted"`, the default, is R3.15's. Such a rule may name sign-off kinds. The two never mix: a batch's offer reads only `submitted` rules, and a judgment's earlier versions only `earlier` rules. Opt-in: with no rule, nothing carries and every existing policy reads what it read before.
2. **The versions.** The commits recorded for the change in its current proposal round, toward the destination judged, after the round's last decline, withdrawal, supersede or return to draft; the newest 8, one per commit. A version a person declined is never carried past. Each is compared with the judged commit directly, never chained through the versions between, so a sign-off cannot ride through a sequence of small edits.
3. **The comparison is per path, before and after.** For every path either version's own diff touches, the entry in the version's parents' tree and in its tree must be the same in both versions. Equal on every path is a rebase, or a carry when every recorded move since was an R3.11 carry; otherwise the change was amended there, or its base moved under it. Comparing "before" makes this a test of the diff a person read: a destination edit merged cleanly into one of the change's files, or a conflict resolved by keeping the change's own file, changes what lands. A version that cannot be read, is conflicted, or passes the bounds (10,000 touched paths together, 100,000 differing paths) is unread and carries nothing.
4. **What counts and what wins.** Where the change's own tree is judged, a `[[require]]` pair with no trusted verdict on the judged tree takes the newest trusted verdict across the allowed versions when it is a pass, and a sign-off rule counts another person's sign-off from an allowed version toward its `count`. The judged tree's verdict wins, a failure never carries, a person's own sign-off on the judged tree that the rule counts, or their fail at any presence, decides for that person (a pass without the presence neither counts nor decides), a person's newest verdict across the allowed versions must pass to carry, and trust is read as on the judged tree: attestor sets, key status at witness time, presence under the destination's `[passkeys]` now, membership now, self exclusion.
5. **Built-ins read only the judged tree.** `builtin:owners`, `builtin:resolution` and `builtin:budget` are handed no versions, so they cannot count one: each is a person's act on one exact tree, and a policy change carried on an old sign-off would let the policy loosen itself.
6. **`ignore` for evidence only.** A rule that names no sign-off kind may list paths whose edits do not stop it, so a test suite survives an edit to documentation. A rule that names a sign-off kind cannot: a sign-off follows only an unchanged diff.
7. **Wherever the own tree is judged.** The gate, a batch's judgment of each member's submitted tree, the automatic service and `EvaluatePolicy` all offer the versions, so a change that queues is not dequeued at landing. A batch's tested evaluation and simulation do not. The web landing's touch still needs a verified sign-off on the exact tree it lands.
8. **The evaluator decides; the daemon offers.** The daemon fills `Input.earlier` with each version's commit, tree, whether it was carried, whether it was compared whole, the paths that differ and its evidence of the rules' kinds. `reef-policy` checks what it is offered (tree, commit, completeness, cuts) and decides. A wrong offer carries less, never more, except a forged `edited` list, which only `reef policy check --input` can supply. Only a version some rule's paths allow is read, and only those rules' kinds, so an amended version adds nothing to `evidence` for CEL to see; earlier objects have a budget of their own, so they never push the judged tree's out of view.
9. **The record.** `Transferred` gains `commit` and `edit`, and `Evaluation.earlier` lists every version offered with each rule's verdict and why not. Both are skipped when empty, so R3.15's records and the corpus read as before, and no migration is needed.

## Consequences

- A rebase or a carry that leaves the change's files alone keeps its review and its cheap checks, when the owners say so, and saves the person a second sign-off and the executor a job per named kind.
- A person's sign-off never survives an edit to the diff (S-343). It does survive a move of what the diff calls, which the comparison cannot see (S-344): the docs say to name only per-file checks, and sign-offs where a review of the diff alone is enough; `unchanged` and `when` narrow a rule; a check no rule names runs on the new tree.
- The record and the proposal view name the version and the edit, so a reviewer can see which sign-off counted and why another did not.
- An older daemon reads a policy with `from` or `ignore` as `invalid_policy`, and drops a stored evaluation with `earlier` or a carried pair as unparsable.

## Alternatives

- **Carry sign-offs across an unchanged diff by default**, with a key to turn it off. Whether a rebase needs a second look is the owners' posture; opt-in keeps every policy as strict as today.
- **R3.11's carry test** (rebasing the old commit onto the new parents gives the new tree). Carries more, but approves files merged from the base that nobody read.
- **No `ignore`.** Smaller, but the row names amends, and for checks it is the same owners' declaration R3.15 trusts.
- **Every predecessor in jj's evolution log.** Covers snapshots never proposed, but depends on what the operation log keeps, is unbounded without a new cap, and a reviewer only ever saw proposed versions.
- **Built-ins follow the same rules.** Would let a policy change carry its owners' sign-off across an amend of the policy.
- **Accept a carried sign-off for a web landing.** The touch exists so a leaked page session cannot land without a person present; a carry is the policy's inference, not a touch.
- **API and CLI only.** Reviewers sign off in the web UI, where "why did my sign-off stop counting" is asked first.
