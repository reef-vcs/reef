# 0099. Evidence transfer rules

- Status: accepted
- Date: 2026-11-29
- Ticket: R3.15 ([brief](../dev-tickets/phase-3/R3.15-evidence-transfer-rules.md))

## Context

The [design](../design.md)'s Landing section says: "Policy can declare an evidence transfer rule for cheap checks such as lint, accepting results from the submitted tree when the hunks commute, so only expensive checks rerun on the batch." The CI load section: "Evidence transfer rules skip cheap checks after a commuting rebase." The scaling section: "Landing is serialized per repository ... which is why the landing gate batches, computes the minimal check set, and transfers cheap evidence."

R3.14 built the place this applies. Under `[landing] checks = "batch"`, each member of a batch is judged again over the evidence on the batch's tested tree, and an executor is asked for every `[[require]]` pair missing there. A batch of changes that each carry a passing `lint` on their own trees still ran `lint` on the batch's tree, even when no change's files were touched by anything else.

Spiked on a scratch repository: three changes on `main`, each with passing `lint`, then `main` moved outside Reef. A batch of all three asked for `lint` again. A diff from A's submitted tree to the tested tree was empty; A's file was byte for byte what was linted. Change C edited line 1 of a ten-line file while the destination moved line 10: the rebase merged cleanly, yet the tested tree's file held both edits and was not the file C's `lint` judged. A clean merge is therefore not the test. A per-file verdict describes the file it was given, not a merged file.

## Decision

1. **A policy table by kind.** `[[transfer]]` names evidence kinds whose verdict on a change's submitted tree may stand for the batch's tested tree, with optional `unchanged` path patterns for the check's configuration and an optional `when`. A rule names kinds, not signers, so every requirement of that kind reads its own attestor sets. A sign-off kind cannot be named: `[owners]`, a `[[signoff]]`, an `[[independent_tests]]` sign-off and `builtin:resolution` count one, and a sign-off is a person's reading of one tree.
2. **The commute test is per path, against the tested tree.** A rule applies only when no path the change touches, and no path its `unchanged` patterns match, has a different entry on the two trees. Paths compare ASCII case-insensitively. This is stricter than hunks commuting, because a per-file verdict cannot stand for a merged file.
3. **Only a batch's tested evaluation.** The gate, `EvaluatePolicy`, `SimulatePolicy` and `checks = "proposal"` never transfer. The destination's policy decides, and a change to `[[transfer]]` is a policy-file change that needs the owners' sign-off and lands in a batch of its own, so it applies from the next batch.
4. **The tested tree wins, a failure never transfers, and only a pass does.** A trusted verdict on the tested tree decides its pair. Transfer fills only a pair with none there, and only from the newest trusted pass on the submitted tree. A failure leaves the pair missing, so the executor checks the tested tree and blame stays on the tree that lands. The submitted evaluation already dequeues a change whose own tree fails.
5. **The evaluator decides; the daemon only offers.** The daemon fills `Input.transfer` with the submitted tree, the tested tree and the changed paths, and adds the submitted tree's evidence. `reef-policy` takes offered objects only when `transfer.tree` is `change.tree` and `transfer.tested_tree` is `batch.tree`, only of kinds a rule names, and records each pair it takes. A daemon bug that offers the wrong tree transfers nothing, and a rule is testable offline with `reef policy check --input`.
6. **The record.** `RuleResult.transferred` names each satisfied pair's evidence, tree and rule, inside the stored tested evaluation. It is `PolicyRuleResult.transferred` (API revision 53), printed by `reef landing show`, and skipped when empty, so old rows and the corpus read as before. No migration.

## Consequences

- A batch whose members all leave their files, and each rule's `unchanged` files, as they submitted them runs no job for a transferred kind. A batch with one member that does not commute keeps the job for that kind, and the tested tree's verdict then decides the pair for every member.
- Owners declare the check local by naming it. Reef cannot tell whether a kind's verdict depends on other files (S-309), so the docs say to name formatting and per-file linters, not type checks, builds or test suites. `unchanged` covers configuration a rule knows about; a configuration file a rule does not list can move without stopping it (S-310).
- A transferred object is never copied to the tested tree. Its record points at the submitted tree, so every client can see where each pair came from (S-311, S-312). Path case and comparison bounds fail closed: a diff past 100,000 paths, a tree that cannot be read, more than 1,000 relevant changed paths, or any input problem transfers nothing (S-313).
- The input carries a `transfer` object CEL does not read, and each offered object's `transferred_from` is visible to attestor `when`s and to CEL over `evidence`, so a policy can exclude or count transferred objects deliberately.
- Carrying evidence or sign-offs across a change's own edits, a `reef rebase` or an R3.11 carry is R3.48's. This table starts from the submitted tree only.

## Alternatives

- **`landing.overlap_total == 0` as the test.** No tree diff, but the overlap is against the destination and earlier members only, misses the later members a head tree carries, and is cut at 1,000.
- **Hunk-level commutation.** More transfers, but a merged file inherited a verdict on a different file, which the spike showed is wrong.
- **A failure on the submitted tree fails the member at once.** Saves a job, but blames a change from a tree other than the one tested.
- **The newest trusted verdict across both trees.** A later pass on the submitted tree could override a failure on the tested tree.
- **`transfer = true` on a `[[require]]`.** Per requirement, so a kind two rules require could transfer for one and not the other.
- **`[landing] transfer = ["lint"]`.** Smallest, but with no `unchanged` and no `when`.
- **No `unchanged` key.** Simpler, but a moved `rustfmt.toml` would not stop a format verdict.
- **A count of transfers per landed change (schema 32).** A count without the evidence ids or the tree, and a migration.
- **Applying the same table at the gate to a change's earlier trees.** The R3.11 carry case needs its own threat analysis of a person's approval of a diff they did not read, so it is R3.48's.
