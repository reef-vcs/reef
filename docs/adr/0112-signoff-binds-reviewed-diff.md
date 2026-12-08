# 0112. A person's sign-off binds to the diff it was given on

- Status: accepted
- Date: 2026-12-07
- Ticket: #477 ([brief](../dev-tickets/phase-3/issue-477-signoff-binds-reviewed-diff.md))
- Amends: [0055](0055-evidence-object-format.md) (decision 1: "two changes with one tree share their evidence" now holds for every object but a person's pass), [0078](0078-stacks.md) (decision 5: a sign-off reaches down from the exact commit the stack lands), [0086](0086-reviewing-from-the-web-ui.md) (the web landing's touch is on the commit it lands), [0106](0106-evidence-across-edits.md) (decision 2: its "Not guaranteed, and older than this decision" sentence is replaced here)

## Context

Evidence binds to a tree (ADR 0055 decision 1). For a check that is right: a test run's verdict describes the files. For a person's sign-off it is not. A person reads a diff, the change from its parents' tree to its tree, and the same tree on top of another base is another diff.

The issue's reproduction, with no `[[transfer]]` rule: `main` holds `b.txt = b`. Change `x` adds `a.txt`, is proposed, and alice signs it off on its tree T1. `main` lands a fix, `b.txt = b2`. The agent rebases `x` and sets `b.txt` back to `b`. The commit's tree is T1 again, but its own diff now reverts main's fix. It lands on alice's sign-off, and main's fix is gone. R3.48 closed this for a sign-off carried from an earlier version, and left the direct path, where the judged commit itself has the signed tree, open.

The issue's comment adds a second path to the same root cause. A revert built by hand, with `EditFiles` or `jj revert` in a workspace, of the newest landing recreates the tree before that landing, which carries that landing's sign-off, so it lands with no new approval. R3.47's revert gate applies only to changes `RevertChange` made.

A second spike found a third path. `x` with `y` on it is proposed as a stack and alice signs off `y` only. `main` moves; `x` is rebased and set back to its first tree, so `y`, rebased, also has its first tree. `y`'s sign-off reaches down to `x`, whose own diff now reverts the fix, and the stack lands. Comparing `y`'s own diff would not catch this: `y`'s parents' tree is `x`'s tree, unchanged.

The daemon already records what a sign-off was given on: `evidence_links` names the change, and the commit the add resolved to. R3.48 reads it for earlier versions only, and the judged tree's own objects, the objects from the members above in a stack, and the web landing's touch never consult it.

## Decision

1. **A person's pass binds to the diff it was given on, for this change.** It counts for the judged commit when the add that first stored it linked it to this change at the judged commit, or at a commit of this change whose parents' tree, recorded at that add, is the judged commit's parents' tree. That is exactly the diff the person saw, and it survives a describe or any rewrite that keeps both trees. A link to another change is the adder's word about this diff, not the signer's, so it does not count (S-345). A tree-only binding would let a duplicate's review count for a change its signer never saw.
2. **Machine checks bind to the tree, unchanged.** A check's verdict describes the files. Executors add checks by tree alone and never name a change; R3.18 reuses them across ancestors and siblings by tree; R3.22's `behavioral-diff` already carries its base in the signed predicate. A per-`[[require]]` opt-in (`bind = "diff"`) is a follow-up if a policy author asks.
3. **Every `pass` whose key's actor is `human` is a person's pass, whatever its kind.** That is a sign-off kind, a `[[require]]` whose attestor set has `actors = ["human"]`, R3.28's resolution sign-offs and R3.20's `budget` raises. The daemon needs no policy to decide it, and no rule can count a person's verdict on another diff. A fail can only take approval away, so binding it would only let an old fail be ignored; fails stay tree-bound.
4. **The reviewed base is recorded at the add.** Schema 38 adds `evidence_links.base_tree_id`, written by `AddEvidence` from the linked commit's parents' tree, merged. Stored envelopes, format 1 and the passkey certificate are unchanged. A link stored before the upgrade has none and counts only on its exact commit. Reading the linked commit's parents' tree from jj at every judgment would need no migration but fails closed once GC drops a rewritten commit; a signed `baseTree` is a new predicate type under ADR 0055 decision 8, and every signer would change.
5. **A person's pass with no link to this change counts toward no rule.** That is `reef evidence add --envelope` without `-r`, a raw `AddEvidence` with no revision, or an object linked to this change only by a later add. Nothing names the diff, and R3.48 already fails these closed for earlier versions. Anyone who stores a person's envelope first, without `-r`, would otherwise make it approve every commit at that tree.
6. **A sign-off reaches down a stack only from the exact commit landed.** A pass on a member above counts for the members below only when its first add linked it to that member at the commit the stack lands. That commit pins every member below as the reviewer saw them; the second spike shows that comparing the top's own diff is not enough. Stopping the reach entirely would make every member need its own sign-off, against ADR 0078's "accepting a prefix is signing its top".
7. **The web landing's touch is on this change at this commit.** Accept names `expected_commit_id`, signs, and links exactly that commit. A touch on another change or diff at the tree is not a person's presence for this landing (S-258). The revert gate already reads the link this way; both now share one filter.
8. **Hand-built reverts need nothing beyond decisions 1 to 7.** A hand-built revert's own diff is new, so any sign-off its policy asks for must be given on it; its checks still count, as for any change at a tree they passed on. An agent that wants to undo a fix can edit it out with a tree that was never landed, which no tree test catches. A policy that wants a person on every change names a sign-off rule. A first-parent history walk for hand-built reverts is a follow-up, not taken.
9. **The refusal is reported structurally.** `PolicyEvaluation.unbound` (fields 14 and 15, API revision 65) lists each person's pass on the judged tree that did not count, newest first, at most 20, with why: `diff`, `base_unknown` or `no_link`. The rule's own message says so, `reef policy eval` and `reef land` print a line, the landing's message (which MCP's `land_change` returns) names the commit to sign, and the proposal view says it above the earlier versions. The proposal view lists the person's sign-off on the tree, so without a reason the person sees a sign-off that does not count.

An unbound pass is taken out of the input before the evaluator runs. It is not in `evidence`, so no rule, CEL expression, attestor set or priority rule sees it. Every other object, every check, every fail and every pass by an `agent` or `executor` key, is read as today.

Where it applies: every read of a judged commit's own tree, at the gate, a batch's judgments, the automatic service, `EvaluatePolicy` and simulation. A batch's tested tree has no link to the change at a commit with that tree, so every person's pass there is unbound and reported; tested evaluations judge `[[require]]` rules only, so this changes nothing but a human attestor set on a batch's tree, which now never counts. R3.48's earlier versions keep `given_on` unchanged.

## Consequences

- A describe, or any rewrite that keeps the tree and the parents' tree, keeps a sign-off. A rebase that changes the base does not, unless a `from = "earlier"` rule carries it, which R3.48 already allows for an unchanged diff.
- A sign-off added without `-r`, and a pre-upgrade link on a commit since rewritten, needs a new sign-off. `reef evidence add` signs `@` and links it; the web UI's **Sign off** and **Accept** link the commit they signed. The CHANGELOG says so.
- Checks are unchanged, so a hand-built revert still lands on the destination's tree's checks, and a policy that asks for no sign-off still lands it (S-379, accepted).
- A person who signs a stale view is bound to the commit they signed, not to a later commit at its tree.
- The daemon stores 40 to 64 bytes per link and reads no jj state on a judgment's path.
- An older daemon drops a stored evaluation that lists `unbound` as unparsable.

## Alternatives

- **The exact commit only.** Simplest, but a describe after review would need a new sign-off.
- **The same diff for any change** (a link to another change at the same tree and base counts). A duplicate's review would count, but a link to another change is the adder's word (S-345).
- **Keep the tree and add a policy key to opt in.** Leaves every existing policy open.
- **Bind checks to the diff too.** Needs executors to link and breaks R3.18's reuse by tree.
- **Read the linked commit's parents' tree from jj at every judgment.** Handles old links and needs no migration, but fails closed once GC drops a rewritten commit, and puts a jj read on the automatic service's frequent path.
- **A signed `baseTree`.** Makes the binding the signer's word rather than the first adder's (closing S-378's "Not fixed"), but under ADR 0055 decision 8 that is a new predicate type, and every signer and the web signer change. A follow-up.
- **Count a tree-only pass as today.** Anyone who stores a person's envelope first, without `-r`, makes it approve every commit at that tree.
- **Stop sign-offs reaching down a stack.** Every member needs its own sign-off, against ADR 0078.
- **The top's own diff for a stack.** Unsafe, as the second spike shows.
- **A first-parent tree rule for hand-built reverts** (a change whose tree is on the destination's history below its head needs a person's touch on its own commit). A bounded walk of the landed history and a new refusal; not taken, because a policy that wants a person on every change names a sign-off rule.
- **Text in the rule's message only.** No API change, but nothing for the web to say why.
