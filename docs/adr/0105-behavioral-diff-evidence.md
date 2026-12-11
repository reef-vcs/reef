# 0105. Behavioral diff evidence: a base tree per job, outcomes parsed from a declared JUnit report, the diff signed in the predicate's behavior and counted only against the evaluation's base

- Status: accepted
- Date: 2026-12-03
- Ticket: R3.22

## Context

The design asks for a behavioral diff: "A behavioral diff evidence kind has the executor run the suite on the base tree and on the proposal and attest to what changed in outcomes: newly passing, newly failing, added, and removed tests, so a change that goes green by removing tests shows as removed tests." R3.05 left room for it: "R3.22 adds `JobSpec.base_tree_id` and the `behavioral-diff` kind, with no protocol version change, since only executors declaring that kind claim such jobs." R3.06's reference executor uploads a check's declared artifacts unparsed, and R3.19 decided that per-test results never become evidence objects: the trusted cap (10,000) and the 64 KiB envelope make one object per test unworkable.

Evidence binds to one tree (ADR 0055); a diff is about two. Nothing carried a base: not a job, not an object, not the policy input. And a base opens a hole as soon as it exists: whoever asks for the job picks it, so an agent could ask for a diff against a commit where the tests it deleted are already gone, and a trusted executor would sign a clean result (S-338).

## Decision

**The job names its base.** `JobSpec.base_tree_id` and `base_commit_id` (API revision 58, the jobs table's base columns in schema 35). A `behavioral-diff` job needs one and no other job may have one (`INVALID_JOB_SPEC`, `field` `base`). `reef job submit --base REV` names it; with a revision and no `--base` it is the revision's single parent. The base is part of the spec digest only when set, so every other job dedupes as before.

**The object signs it.** The predicate gains an optional field, `behavior`, only on kind `behavioral-diff`: `baseTree`, the counts `tests`, `baseTests`, `newlyFailing`, `newlyPassing`, `newlySkipped`, `added`, `removed`, `unchanged`, the first 50 changed tests, and `changesTotal`. Every reader checks that the counts partition both trees' tests (`INVALID_EVIDENCE`, `field` `behavior`). Format 1 stays format 1: an older Reef keeps the field in `Predicate.unknown`. A job accepts a `behavioral-diff` object only when its `behavior.baseTree` is the job's base (`JOB_EVIDENCE_MISMATCH`, `field` `base`).

**What the result means.** `fail` when a test fails on the tree that did not fail on the base (newly failing, or added and failing), or when the tree does not build; `pass` otherwise, with removed and newly skipped tests counted rather than failed; `error` when there is nothing to compare. A repository decides about removed and skipped tests in policy.

**Policy counts a diff only against the evaluation's base.** The input gains `behavior_base`, which the daemon fills: the change's single parent's tree at the gate, in `reef policy eval` and in simulation (one lookup in `read_change`, so they cannot differ), and the destination head's tree in a batch's tested evaluation, whose trial tree is the batch's combined effect on that head. The evaluator considers a `behavioral-diff` object only when its `behavior.base_tree` equals a non-empty `behavior_base`, and rejects any other as `other_base`. A merge, a change on the root, or a change whose parent's tree is conflicted has no base: no behavioral diff counts for it, a `[[require]]` naming the kind gets a diagnostic, and the automatic service reports `needs` instead of asking. CEL reads the counts as `evidence[].behavior`, so a `[[signoff]]` can ask a person whenever a test is removed or skipped (S-342); CEL's `evidence` holds a behavioral diff only when it is on the evaluation's base, so no expression can be met by a diff against a base the requester chose (S-338 again, found in review).

**The landing asks with the right base.** A proposal's job is against the change's parent; a batch's trial job against the head the batch builds on.

**The reference executor (R3.22's second pull request)** runs the `test` checks that declare a JUnit `report` on both trees, each with its own `reef-checks.toml`, parses the reports with quick-xml (no DTD, XML's five entities only), signs one object per pair and uploads the full list as `behavioral-diff.json` (a name a reader would refuse, over 256 bytes or with a control character, is listed cut and marked with its hash, so the list never costs the pair its object), and keeps parsed base outcomes per base tree, target and declarations, bounded by `[run] base_outcomes`. Only an executor whose sandbox ends every process a check starts (bubblewrap) claims the kind: on Seatbelt and `kind = "none"` a check's process can escape into its own session and fail a later base run, so those executors fail closed until that escape is fixed (S-341). *Amended by [0115](0115-seatbelt-process-mark.md):* Seatbelt contains a check's processes by the mark its profile refuses, so it claims the kind again when the mark works.

## Consequences

- A behavioral diff runs the suite twice; the executor's cache of base outcomes makes it once per base in the common case, at the cost that a flaky base result stands until the base moves.
- A CI system that signs diffs by hand must sign against the change's parent; one that diffs against the trunk is rejected `other_base`, and the rejection says so.
- A merge gets no diff that counts. A repository that requires the kind and must land merges scopes the rule to single-parent changes and asks a person's sign-off for the rest (`docs/policy.md`'s recipe); scoping the rule alone would let an agent skip the diff by making its change a merge (found in review). `reef job submit --base` still runs a diff for a person to read.
- `[[transfer]]` of `behavioral-diff` applies only to a member's diff against the destination head's tree; it then stands for the combined tree, as any transferred verdict does.
- Policies that read `e.behavior` are `invalid_policy` to an older daemon, as every new input field is.

## Alternatives

- **Fail a diff that removes or skips a passing test.** Rejected: deleting tests is often legitimate, and a `fail` can only be replaced by a newer `pass` on that tree, while a sign-off can be scoped by path and given by a person.
- **Always diff against the destination's current head.** Rejected: it mixes in others' landings and changes with every landing, so evidence would go stale constantly. The parent isolates the change's own effect.
- **A separate check declared with `kind = "behavioral-diff"` and its own command.** Rejected: a second declaration of the same command, and a change to the test command would not show as outcome changes.
- **Run the base every time.** Rejected for the default: every proposal on one parent and every batch on one head shares the base run. `[run] base_outcomes = 0` turns reuse off.
- **One evidence object per test.** Ruled out by R3.19: the trusted cap and the envelope size, and finer objects count for nothing.
- **A base the requester names, unchecked.** Rejected: it is S-338's hole.
