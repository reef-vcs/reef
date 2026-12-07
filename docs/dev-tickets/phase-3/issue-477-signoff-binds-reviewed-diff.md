# Issue #477: a sign-off binds to the diff it was given on

Phase 3 · Size M, one pull request (API revision 66, schema 39 with migration `0046_evidence_link_base.sql`, ADR 0112, threat rows S-376 to S-379; S-380 unused) · Fixes: issue #477 and its comment's hand-built revert path for sign-offs · Builds on: R3.01 (evidence format and links, ADR 0055), R3.07 (sign-off rules), R3.10 (stacks, ADR 0078), R3.31 and R3.43 (Accept, verified presence, the web landing's touch, ADR 0085 and 0086), R3.48 (the first-add link, ADR 0106), R3.47 (the revert gate, ADR 0107) · Interacts with: R3.18 (briefed beside it), R3.36 (slots only) · Branch: `issue-477-signoff-own-diff`

## Context

Evidence binds to a tree (ADR 0055 decision 1: "two changes with one tree share their evidence"). For a check that is right: a test run's verdict describes the files. For a person's sign-off it is not: a person reads a diff, the change from its parents' tree to its tree, and the same tree on top of another base is another diff.

The issue's reproduction, with no `[[transfer]]` rule: `main` holds `b.txt = b`. Change `x` adds `a.txt`, is proposed, and alice signs it off on its tree T1. `main` lands a fix, `b.txt = b2`. The agent rebases `x` and sets `b.txt` back to `b`. The commit's tree is T1 again, but its own diff now reverts main's fix. It lands on alice's sign-off, and main's fix is gone.

R3.48 (#471) closed this for a sign-off carried from an earlier version: such a sign-off counts only through the recorded commit the add that first stored it linked it to (`given_on`). The direct path, where the judged commit itself has the signed tree, is older than R3.48 and still open. ADR 0106 (decision 2, "Not guaranteed, and older than this decision") and S-346 ("Not fixed, and older than R3.48") record it.

The issue's comment adds a second path to the same root cause: a revert built by hand (`EditFiles`, or `jj revert` in a workspace) of the newest landing recreates the tree before that landing, which carries that landing's sign-off, so it lands with no new approval. R3.47's revert gate applies only to changes `RevertChange` made.

### What was verified while writing this ticket

Reef at `36cfec0e` (API revision 64, `crates/reef-api/src/lib.rs:49`, its last digest R3.26's at `:260`; schema 37, the count of the 37 files in `crates/reef-daemon/src/db/migrations/`, the last `0044_undo_records.sql`; ADR 0110 the latest; threat rows to S-370). Slots reserved for this ticket: **API revision 66**, **schema 39** with **`0046_*`**, **ADR 0112**, **S-376 to S-380**, branch `issue-477-signoff-own-diff`. It uses all of them but S-380. R3.18 (revision 65, schema 38 `0045_*`, ADR 0111, S-371 to S-375) and R3.36 (revision 67, schema 40 `0047_*`, ADR 0113, S-381 to S-385) are briefed beside it. `API_DIGESTS` must have exactly `API_REVISION` entries and the schema version is the count of migrations (`SCHEMA_VERSION = MIGRATIONS.len()`, `reef-daemon/src/db/mod.rs:261`), so **whichever of the three merges first takes the next free API revision and schema version** (65 and 38 if this one is first), and the others take the next; migration file numbers (`0046`), ADR numbers and S-rows are fixed by the slot and do not move (`db/mod.rs:99-119`). Paths are under `crates/` unless they start with `docs/` or `web/`.

**It reproduces on `main`.** A spike test added to `reef-daemon/tests/earlier.rs` (and removed again; the workspace has no changes) ran the issue's scene with that file's helpers (`fixture`, `setup` with `policy("")`, `commit_on`, `propose`, `review`, `reverted_on_main`, `evaluate`, `land`, `read_at`):

```text
SPIKE review=Satisfied checks=Satisfied earlier=0
SPIKE outcome=Landed reason=Unspecified main b.txt="b\n"
```

The reverted commit has `x`'s first tree and a new commit id; `EvaluatePolicy` offers no earlier version (none at another tree) and counts alice's sign-off directly on the judged tree; `reef land` lands it and `main`'s `b.txt` goes back from `b2` to `b`. A second spike found the same flaw through a stack (see below):

```text
SPIKE y tree same=true y commit same=false
SPIKE stack outcome=Landed reason=Unspecified message="" main b.txt="b\n"
```

Read in the code:

- **The gate reads evidence by tree.** `judge_with` reads every object on `context.evidence_tree`, else the change's tree (`reef-daemon/src/landing/mod.rs:899-909`), and hands them to the evaluator as `input.evidence`. Nothing asks which commit or diff an object was given on. The same read is in `EvaluatePolicy` for one change (`service/policy.rs:1252-1262`), `SimulatePolicy` (`service/policy/simulate.rs:635-637`), and R3.15's offer of a batch member's submitted tree (`landing/mod.rs:929-940`). `judge_with` is the one judgment the gate (`judge_slots`, `:1799`), a batch's formation and landing (`landing/batch.rs:631`, and its members' `context`, `:164-172`), the automatic service and `EvaluatePolicy` over a stack all call.
- **The evaluator counts a sign-off on any tree it is handed.** `is_signer` (`reef-policy/src/eval.rs:551-557`) and `is_signoff` (`:562-567`) check kind, key status, actor `human`, identity kind `person`, membership, result and presence; `signed` (`:2091`) counts each judged-tree object they accept, one per identity. R3.21's priority does the same over `input.evidence` before any rule (`reef-policy/src/priority.rs:57-63`).
- **R3.48 binds only earlier versions.** `earlier::offer` skips a version whose tree is the judged tree (`service/policy/earlier.rs:185`), because that tree's objects are already in `evidence`; `given_on` (`:252-284`) keeps a version's sign-off only when `Db::first_add_links` names that version's commit.
- **The record that binds a sign-off to a commit exists.** `evidence_links(repo_id, change_id, evidence_id, commit_id, linked_at)` (`db/migrations/0007_evidence.sql:19-22`). `AddEvidence` writes the link in the evidence's own transaction (`db/evidence.rs:326-337`, `service/evidence.rs:940-945`) when the request names a revision; `link_of` resolves it, and refuses a revision whose tree is not the statement's subject (`EVIDENCE_TREE_MISMATCH`, `service/evidence.rs:784-829`, the check at `:817`). `Db::first_add_links` (`db/evidence.rs:721-745`) returns, per object, the commit the add that first stored it linked it to for one change (`linked_at = added_at`). A landing's pins also write links (`db/landings.rs:430-435`), never at the evidence's `added_at`, so never a first add.
- **Who links.** `reef evidence add` signs `@` unless `-r` names another revision and sends the commit it read (`reef-vcs/src/cli/evidence.rs:875-878`, `:1002`); the web UI's **Sign off** and **Accept** send the commit they signed (`web/src/sign/signoff.ts:50`, `:65`); the automatic service's advice for a budget raise passes `-r` (`landing/automatic/judge.rs:704-710`); the revert refusal's advice passes `-r` (`landing/revert.rs:90`). Only `reef evidence add --envelope … ` without `-r`, and raw `AddEvidence` calls with no `revision`, store an object by tree alone.
- **A passkey approval binds the commit through the daemon's record.** The certificate's challenge covers the statement's SHA-256 (kind, result, target, tree) and the change id, not the commit (`reef-evidence/src/webauthn/mod.rs:435-490`). `presence_key` refuses a link to any commit but the one the approval named (`service/evidence.rs:893-899`, `PRESENCE_STATEMENT_MISMATCH` `field` `commit`, ADR 0106). A commit pins its parents, so the approved commit pins the diff.
- **jj gives a commit's own base.** `Commit::parent_tree(repo.index())` is the parents' tree, merged for a merge; `MergedTree::tree_ids().as_resolved()` is its single tree id, `None` when the parents merge with a conflict (`reef-lib/src/jj/land.rs:370-387`, R3.48's `version_diff`). `files::single_parent` (`reef-lib/src/jj/files.rs:1436-1455`) gives only a single non-root parent's tree, and is what `read_change` records as `base` (`service/policy.rs:338-344`, `behavior_base` at `:1330`). Given two commits with the same tree, their own diffs are equal on every path exactly when their parents' trees are equal: a path the base changes and the diff does not touch would change the tree too. So for a judged-tree object, "the same own diff" is "the same parents' tree", one id comparison.
- **Stacks reach down by tree.** `signoffs_above` adds every object of a sign-off kind on the submitted trees of the members above (`landing/mod.rs:1091-1118`), from `JudgeContext.above: Vec<String>` (`:707`), filled by `judge_slots` (`:1837-1843`) and a batch's formation (`landing/batch.rs:516-527`, `:616-620`). The second spike: `x` with `y` on it, proposed as a stack, alice signs off `y` only; `main` moves; `x` is rebased and set back to its first tree, so `y`, rebased, also has its first tree. `y`'s sign-off reaches down to `x`, whose own diff now reverts the fix, and the stack lands. Comparing `y`'s own diff would not catch this: `y`'s parents' tree is `x`'s tree, unchanged.
- **The web landing's touch reads by tree.** `touch::require` (`landing/touch.rs:234-275`) accepts any passkey-verified `signoff` pass on the commit's tree (`touched`, `:384-392`), for any change or diff. R3.47's revert gate (`landing/revert.rs:27-62`) already requires the touch's first add to have linked it to this change at this commit.
- **Diagnostics today.** The landing's message names only the blocking rules (`policy_message`, `landing/mod.rs:1182-1206`), and MCP's `land_change` returns that message (`reef-vcs/src/mcp/tools.rs:1658-1678`, `BriefLanding.message`). Signature failures are dropped from the input and reported on the missing need afterwards (`reject_invalid`, `service/policy.rs:190-216`), the pattern this ticket copies. `PolicyEvaluation` ends at field 13 (`earlier`, `reef-api/proto/reef/api/v1/policy.proto:343`); `Evaluation` is `deny_unknown_fields` (`reef-policy/src/eval.rs:376-411`), and stored evaluations are parsed leniently, so a new field is `serde(default)` and skipped when empty, as R3.48 did.
- **ADR 0055 forbids a binding field in the v1 predicate.** Decision 8: "a later Reef may add optional predicate fields, which never change what an existing field means, and a v1 reader that ignores them reaches the same decision." A signed `baseTree` that older daemons ignore would let them count the sign-off by tree, a different decision; a signed base needs a new predicate type.
- **Tests that store a person's pass by tree alone** (they break under decision 5 and must link): the `add` or `sign_off` helpers of `reef-daemon/tests/policy.rs:223-257`, `stacks.rs:278-300`, `independent_tests.rs:251-270`, `explain.rs:265-295`, `landed_history.rs:239-266`, `conflict_tiers.rs:427`, `keyless.rs:157-190` and `:795-806`, `batch.rs:236-245`, `budgets.rs:257-270` (`raise`); and in `earlier.rs`, `review_as(…, false)` (`:282-308`). `web/e2e` and `reef-vcs/tests/verified.rs` sign through the CLI with `-r` or the web UI, which link.

## Root cause

A person's sign-off is about a diff, and Reef stores and reads it as a claim about a tree. The link that names the diff (the commit the first add named) exists and R3.48 reads it for earlier versions, but the judged tree's own objects, the objects from the members above in a stack, and the web landing's touch never consult it.

## Decisions (taken 2026-12-07)

The user took every recommendation on 2026-12-07. The options not taken stay as the record; the rest of the brief follows the decisions.

1. **What a person's pass binds to.** *Decided (as recommended):* (b) **the diff it was given on, for this change**: it counts for the judged commit when the add that first stored it linked it to this change at the judged commit, or at a commit of this change whose parents' tree, recorded at the add, is the judged commit's parents' tree. *Why:* that is exactly the diff the person saw, and it survives a describe or any rewrite that keeps both trees. *Options:* (a) the exact commit only: simplest, but a describe after review needs a new sign-off; (c) the same diff for any change (a link to another change at the same tree and base counts): a duplicate's review would count, but a link to another change is the adder's word (S-345); (d) keep the tree and add a policy key to opt in: leaves every existing policy open.
2. **What machine checks bind to.** *Decided (as recommended):* (a) **the tree, unchanged**. *Why:* a check's verdict describes the files; executors add checks by tree alone and never name a change; R3.18 reuses checks across ancestors and siblings by tree; R3.22's `behavioral-diff` already carries its base in the signed predicate. *Options:* (b) the diff too, which needs executors to link and breaks R3.18's reuse; (c) a per-`[[require]]` opt-in (`bind = "diff"`), a follow-up if someone asks.
3. **Which objects are a person's.** *Decided (as recommended):* (b) **every `pass` whose key's actor is `human`**, whatever its kind: sign-off kinds, a `[[require]]` whose attestor set has `actors = ["human"]`, R3.28's resolution sign-offs and R3.20's `budget` raises. *Why:* the daemon needs no policy to decide it, and no rule can count a person's verdict on another diff. *Options:* (a) passes of the policy's sign-off kinds only, as R3.48's `given_on`: a `[[require]]` with human attestors stays tree-bound; (c) fails too: a fail can only take approval away, so binding it would only let an old fail be ignored.
4. **Where the reviewed base comes from, and old evidence.** *Decided (as recommended):* (a) **record it at the add**: schema 39, `evidence_links.base_tree_id`, written by `AddEvidence` from the linked commit; a link stored before the upgrade has none and counts only on its exact commit. Stored envelopes, format 1 and the passkey certificate are unchanged. *Why:* no jj read on the judgment's path (the automatic service judges often), it survives GC dropping the old commit, and it is what the daemon read when the person signed. *Options:* (b) read the linked commit's parents' tree from jj at every judgment: no migration, handles old links, fails closed once GC drops a rewritten commit; (c) a signed `baseTree`: under ADR 0055 decision 8 that is a new predicate type (`urn:reef-vcs:evidence:v2` or a sign-off type), every signer and the web signer change, and old sign-offs still need (a) or (b): L, a follow-up (it would also close S-378).
5. **A person's pass with no link to this change** (`reef evidence add --envelope` without `-r`, a raw `AddEvidence` with no `revision`, or linked to this change only by a later add). *Decided (as recommended):* (a) **it counts toward no rule**, and the evaluation says so. *Why:* nothing names the diff; R3.48 already fails these closed for earlier versions. *Options:* (b) count it by tree as today: anyone who stores a person's envelope first, without `-r`, makes it approve every commit at that tree.
6. **Sign-offs reaching down a stack.** *Decided (as recommended):* (a) **only from the exact commit landed**: a pass on a member above counts for the members below only when its first add linked it to that member at the commit the stack lands. *Why:* that commit pins every member below it as the reviewer saw them; the second spike shows that comparing the top's own diff is not enough. *Options:* (b) the top's own diff, as decision 1: unsafe, as above; (c) stop sign-offs reaching down: every member needs its own sign-off, against ADR 0078's "accepting a prefix is signing its top".
7. **The web landing's touch.** *Decided (as recommended):* (a) **a touch on this change at this commit**, as R3.47's revert gate reads it. *Why:* the web landing names its commit (`expected_commit_id`) and Accept signs and links exactly that commit; the touch is a person's presence for this landing, so a touch on another change or diff at the tree must not count (S-258). *Options:* (b) decision 1's rule (same parents' tree), one predicate everywhere but a jj read in the web landing; (c) unchanged, by tree.
8. **Hand-built reverts (the issue's comment).** *Decided (as recommended):* (a) **nothing beyond decisions 1 to 7**: a hand-built revert's own diff is new, so any sign-off its policy asks for must be given on it; its checks still count, as for any change at a tree they passed on. *Why:* an agent that wants to undo a fix can edit it out with a tree that was never landed, which no tree test catches; a policy that wants a person on every change names a sign-off rule. *Options:* (b) the comment's rule: a change whose tree is a tree on the destination's first-parent history below its head needs a person's touch on its own commit, as a recorded revert does (a bounded walk of the landed history, about 200 lines more, and a new refusal).
9. **How the refusal is reported.** *Decided (as recommended):* (a) **structured**: `PolicyEvaluation.unbound` (API revision 66), a line in `reef policy eval` and `reef land`, a clause in the landing's message (which MCP's `land_change` returns), a line in the web proposal view, and the rule's own message. *Why:* the proposal view lists the person's sign-off on the tree, so without a reason the person sees a sign-off that does not count. *Options:* (b) text in the rule's message only: no API change, nothing for the web to say why.

### The rule

Terms, for one judgment of change `C` at commit `J` with tree `T`:

- **A person's pass**: an object read on `T` with `result` `pass` and `key.actor` `human` (as `key_of` fills it from the certificate), whatever its kind, key status or presence.
- **`base(J)`**: the tree of `J`'s parents, merged (`files::parents_tree_id`, below); `None` when they merge with a conflict.
- **Bound**: the add that first stored the object linked it to `C` at commit `L` (`Db::first_add_links`), and `L == J`, or the link's `base_tree_id` is set and equals `base(J)`. `L`'s tree is `T`: `link_of` refuses any other.

A person's pass on `T` that is not bound is taken out of the input before the evaluator runs. It is not in `evidence`, so no rule, CEL expression, attestor set or priority rule sees it, and it is reported in the evaluation's `unbound`. Every other object (checks, every fail, every pass by an `agent` or `executor` key) is read as today.

Why it is **unbound** (`why`): `diff` (linked to `C` at `L`, whose recorded base differs), `base_unknown` (linked to `C` at `L ≠ J` with no recorded base: a link from before the upgrade, or `L`'s parents merge with a conflict), `no_link` (its first add linked it to no change, or to another change).

Where it applies: every read of a judged commit's own tree: `judge_with` (`landing/mod.rs:899-909`, and the R3.15 offer at `:929-940`, which is the same tree), `EvaluatePolicy` for one change (`service/policy.rs:1252-1262`), and `SimulatePolicy` (`simulate.rs:635-637`, with the simulated commit). A batch's tested tree (`context.evidence_tree`) has no link to `C` at a commit with that tree, so every person's pass there is unbound and reported; tested evaluations judge `[[require]]` rules only (`batch.rs:267-306`), so this changes nothing but a human attestor set on a batch's tree, which now never counts. R3.48's earlier versions keep `given_on` unchanged.

Stacks (decision 6): `JudgeContext.above` becomes `Vec<AboveMember { change: String, commit: String, tree: String }>`; `signoffs_above` keeps an object only when `first_add_links(repo, &above.change, …)` names `above.commit`. Objects from above that are not kept are not reported (they are other changes' evidence).

The web landing's touch (decision 7): `touch::require` keeps a touch only when `first_add_links(repo, info.change_id, …)` names `info.commit_id`, exactly as `revert::unaccepted` does (`revert.rs:52-61`); share that filter as one function in `touch.rs` (`linked_here`) that both call.

### The record: schema 39

Migration `crates/reef-daemon/src/db/migrations/0046_evidence_link_base.sql`:

```sql
-- #477: the tree of the linked commit's parents, merged, as the add read it. A person's pass
-- is about that commit's own diff, from this tree to the evidence's tree. NULL for a link
-- written before this migration, a landing's pin, or a commit whose parents merge with a
-- conflict. Released migrations are never edited.
ALTER TABLE evidence_links ADD COLUMN base_tree_id TEXT;
```

Add `("0046_evidence_link_base", include_str!(…))` after `0044_undo_records` in `MIGRATIONS` (`db/mod.rs:249-252`), the sentence "`0046_evidence_link_base` (#477; `0045` is R3.18's slot)" to its doc comment (`:99-119`), and the name to both lists in `migrations_are_recorded_by_name` and `a_version_one_database_gains_the_base_cache` (`:1046-1048`, `:1112-1114`). No backfill: an old link reads `NULL` and binds only on its exact commit. Backups and `repo forget` (`db/repositories.rs:210`) copy and delete the table whole; nothing else changes.

### The API: revision 66

```proto
// policy.proto
// A person's pass on the judged tree that did not count, because it was not
// given on the judged commit's diff (#477).
message PolicyUnboundEvidence {
  string evidence_id = 1;
  string kind = 2;
  // The signer's identity name (its id when it has none).
  string identity = 3;
  // The commit of this change the add that first stored it linked it to;
  // empty when that add linked it to no change or another change.
  string commit_id = 4;
  // diff, base_unknown or no_link.
  string why = 5;
}

message PolicyEvaluation {
  …
  // A person's passes on the judged tree that did not count (#477): newest
  // first, at most 20.
  repeated PolicyUnboundEvidence unbound = 14;
  // How many there were.
  uint32 unbound_total = 15;
}
```

Fields 14 and 15 assume `PolicyEvaluation` still ends at 13; R3.18 adds fields to it too, so if it merges first, take the next free numbers (see Risks). Bump `API_REVISION` to the next free revision and append one `API_DIGESTS` entry (`// #477: PolicyUnboundEvidence, PolicyEvaluation.unbound and unbound_total.`). Every evaluation the API returns carries them: `EvaluatePolicy`, `LandChange`, `GetLanding`, `ListLandings`, `SimulatePolicy`, proposals' stack evaluations.

### Messages

- **The rule.** For each unsatisfied rule with a `signoff` need (`[[signoff]]`, `builtin:owners`, `builtin:resolution`, `[[independent_tests]]`) whose `kinds` contain an unbound object's kind, append to its message, once per identity, at most three, then `and N more`: `; alice's signoff on this tree was given on commit 1a2b3c4d5e6f, whose diff differs: sign off again on 9f8e7d6c5b4a` (`diff`), `…was given on commit 1a2b3c4d5e6f, from before Reef recorded what it reviewed: sign off again on 9f8e7d6c5b4a` (`base_unknown`), `…was stored without this change's revision: sign off again with -r 9f8e7d6c5b4a` (`no_link`). For a missing `[[require]]` need of the same kind and target, add a `Rejected { evidence_id, why: "unbound" }`, as `reject_invalid` does with `signature_invalid`.
- **The landing.** `policy_message` appends ` (a person's sign-off on this tree was given on another diff: sign off again on <J, 12 hex>)` when `unbound` is not empty and the decision is `Block`.
- **CLI.** `render_rules` (`reef-vcs/src/cli/policy.rs:353`), used by `reef policy eval` and `reef land`, prints after the earlier-version lines one line per entry, then `and N more` when `unbound_total` exceeds the list: `not counted: signoff by alice, given on 1a2b3c4d5e6f, whose diff differs`, `… given on 1a2b3c4d5e6f, from before Reef recorded its base`, `… stored without this change`. `evaluation_of` (`:877`) maps the fields back. JSON output carries them as fields.
- **Web.** The proposal view's evidence section (`web/src/views/Proposal.tsx:296-330`) shows, above the earlier-trees list, one line per entry from `unboundWords` in `proposal-words.ts`: "alice's signoff on this tree was given on 1a2b3c4d, whose diff differs from this version's. It does not count here." (`base_unknown`: "…was given on 1a2b3c4d before Reef recorded what it reviewed. It does not count here."; `no_link`: "…was added without this change. It does not count here.").

### What does not change

The evidence format (format 1, ADR 0055), stored envelopes, the passkey certificate and its challenge, `AddEvidence`'s request, `ListEvidence` and `GetEvidence`, R3.48's `[[transfer]]` and `given_on`, R3.47's revert gate, checks and every other object that is not a person's pass, and the automatic service's evaluation key (`landing/automatic/mod.rs:659`: a new sign-off is a new object on the tree, so the key changes and the change is judged again).

## Deliverables

One pull request, M: about 620 lines of code, 650 of tests (of which about 150 are the helper changes in existing test files), and 200 of prose.

| Part | Files | Size |
| --- | --- | --- |
| `reef-lib`: `files::parents_tree_id(repo, &CommitIdHex) -> Result<Option<String>, FileError>` beside `single_parent`: `commit_of`, then `commit.parent_tree(repo.index()).await?.tree_ids().as_resolved().map(ObjectId::hex)` (as `land.rs:374`), and a unit test (a single parent, a merge, a commit on the root, a conflicted merge giving `None`) | `reef-lib/src/jj/files.rs`, its tests | about 30 + 60 |
| Migration, `EvidenceLinkRow.base_tree_id: Option<String>`, the insert, `first_add_links` returning `HashMap<String, FirstLink { commit_id, base_tree_id }>` and its two callers (`earlier.rs:267`, `revert.rs:58`) updated; the unit test `a_first_add_link_is_the_one_written_with_the_evidence` (`db/evidence.rs:855`) extended to the base | `db/mod.rs`, `db/migrations/0046_evidence_link_base.sql`, `db/evidence.rs`, `service/policy/earlier.rs`, `landing/revert.rs` | about 70 |
| `link_of` returns `(change, commit, Option<base_tree>)`, read with `files::parents_tree_id` in its read; the link row carries it | `service/evidence.rs` | about 20 |
| `ChangeRead.base_tree` (beside `base`, `service/policy.rs:146-156`, `:338-344`); `Judged { change, commit, base_tree }`; `bind(state, repo, &Judged, &mut EvidenceRead) -> Result<Vec<reef_policy::Unbound>, Status>` (one `first_add_links` call for the persons' passes); `report_unbound(&mut Evaluation, Vec<Unbound>)` beside `reject_invalid` | `service/policy.rs` | about 160 |
| Callers: `judge_with` (bind after the read at `:899`, report beside `reject_invalid` at `:1020`), the R3.15 offer (`:929`), `EvaluatePolicy` (`:1256`, report at `:1338`), `SimulatePolicy` (`simulate.rs:636`, in `judge`) | `landing/mod.rs`, `service/policy.rs`, `service/policy/simulate.rs` | about 60 |
| Stacks: `AboveMember`, `signoffs_above` by exact commit, `judge_slots` and `batch.rs` fill it (the batch tuple at `:516-527` gains `change_id` and `queued_commit` from `landing.changes.first()`) | `landing/mod.rs`, `landing/batch.rs` | about 60 |
| The touch: `touch::linked_here` shared with `revert.rs`, used by `require` | `landing/touch.rs`, `landing/revert.rs` | about 30 |
| `policy_message`'s clause | `landing/mod.rs` | about 15 |
| `reef-policy`: `Unbound { evidence_id, kind, identity, commit, why }` (`JsonSchema`, `policy.Unbound`), `Evaluation.unbound` and `unbound_total` (`serde(default)`, skipped when empty or zero), `MAX_UNBOUND = 20`, exported from `lib.rs` | `reef-policy/src/eval.rs`, `lib.rs` | about 40 |
| API: the message, two fields, the revision, the digest; `evaluation_message` (`service/policy.rs:956`) maps them | `reef-api`, `service/policy.rs` | about 50 |
| CLI: `render_rules`, `evaluation_of`, a unit test | `reef-vcs/src/cli/policy.rs` | about 50 + 40 |
| Web: `unboundWords`, the lines in `Proposal.tsx`, a test in `proposal.test.tsx` | `web/src/views/` | about 40 + 40 |
| Daemon tests (below) and the helper changes in existing files | `reef-daemon/tests/` | about 510 |
| ADR 0112, threat rows, docs, CHANGELOG | `docs/`, `CHANGELOG.md` | prose, about 200 |

What would push it to L, and is kept out: a signed base (decision 4 (c)), the first-parent tree rule for hand-built reverts (decision 8 (b)), binding checks (decision 2 (b)).

## Order of work

1. **The regression test first** (test 1), on `main`: it fails (the change lands). Commit it with the fix, not alone.
2. `files::parents_tree_id` and its test.
3. The migration, the link's base, `first_add_links` and its callers, `link_of`; tests 9 and 10.
4. `bind` and `report_unbound`, `ChangeRead.base_tree`, the callers; `reef-policy`'s `Unbound`; tests 1 to 7.
5. Stacks and the touch; tests 8, 11, 12.
6. API revision 66, `evaluation_message`, CLI, `policy_message`, web; tests 13 to 15.
7. The existing tests' helpers (link every person's pass to the change's commit), then the full `reef-daemon` suite.
8. Documentation, ADR 0112, threat rows, CHANGELOG.

## Tests

In `reef-daemon/tests/earlier.rs` unless named otherwise (its helpers already build every scene here; change its module comment to "Evidence and sign-offs across an edit (R3.48), and a person's sign-off bound to the diff it was given on (#477)"). Each uses `policy("")` (no `[[transfer]]`) unless it says `REVIEWED`.

1. **`a_signoff_on_the_reviewed_tree_does_not_approve_another_diff`** (the regression test, the issue's reproduction): `x` on `main` adds `a.txt`; propose; `review(x)`; `reverted_on_main` (main fixes `b.txt`, `x` rebased, `b.txt` set back, proposed; its tree is `x`'s first). `EvaluatePolicy`: `review` unsatisfied, `checks` satisfied (the lint counts by tree), `unbound` is one entry `(evidence of alice's signoff, "signoff", "alice", x.commit_id, "diff")`, `unbound_total` 1, and `review`'s message contains `given on <x.commit_id[..12]>`. `reef land` is `Blocked`, reason `Policy`, its message contains `sign off again on <reverted.commit_id[..12]>`; `main`'s `b.txt` is still `b2`. Then alice signs off the reverted commit (`review(reverted)`), and it lands.
2. **`a_signoff_counts_on_a_rewrite_with_the_same_diff`**: `x` proposed, reviewed; `describe_change` on `x` (new commit, same tree and parent); propose again; `review` satisfied with alice's original object, `unbound` empty; it lands.
3. **`a_signoff_by_tree_alone_counts_nowhere`**: `review_as(x, linked = false)` on the proposed `x`: `review` unsatisfied, `unbound` why `no_link`, `commit_id` empty; the lint still counts. (Replaces nothing: `a_signoff_by_tree_alone_does_not_carry` stays, with its helper still unlinked.)
4. **`a_signoff_linked_to_another_change_counts_nowhere`**: two changes at one tree on one base (as `a_signoff_added_again_for_another_change_does_not_carry`); alice's sign-off first added with `-r` the other change's commit, then again with `x`'s: on `x`, `review` unsatisfied, why `no_link`.
5. **`an_old_link_binds_only_its_commit`**: add alice's sign-off on `x`, then clear its base through SQL (`UPDATE evidence_links SET base_tree_id = NULL`, as `passkeys.rs:1328` edits links), describe `x`, propose: unsatisfied, why `base_unknown`; and on the undescribed `x` (a second change, same steps without the describe) it counts.
6. **`a_persons_require_pass_is_bound_too`**: a policy with `[attestors.people] identities = ["alice"] actors = ["human"]` and `[[require]] name = "review" kinds = ["review"] attestors = ["people"]`; alice's `review` pass on `x`, then `reverted_on_main`: the requirement is missing, its need lists the object as `rejected` with why `unbound`.
7. **`an_unbound_pass_is_not_in_the_input`**: test 1's scene, `EvaluatePolicyRequest.include_input = true`: the `evidence` of the returned `input_json` holds the lint and no `signoff` object, so neither CEL nor R3.21's priority (`priority.rs:57-63`, which reads the same input) can see it.
8. **`stacks::an_old_top_signoff_does_not_reach_a_reverting_change_below`** (`tests/stacks.rs`, the second spike): `x`, `y` on `x`, proposed as a stack; alice signs `y` (linked); a lint on both trees; `main` moves; `x` rebased and set back to its first tree; the stack proposed again; `reef land` on `y`: `x` blocked by policy, `main`'s `b.txt` is `b2`. Then alice signs the new `y`, and the stack lands. The existing `signoff_reaches_only_ancestors` (`stacks.rs:915`) and `gate_lands_the_signed_prefix` keep passing once their `sign_off` helper links to the top's commit.
9. **`db::evidence::tests::a_link_records_its_base`** (unit): a link row with a base reads back through `first_add_links` as `FirstLink { commit_id, base_tree_id: Some(…) }`; one with none as `None`.
10. **`evidence::a_link_records_the_commits_base`** (`tests/evidence.rs`): `AddEvidence` with `revision` a commit on a merge of two parents records the merged parents' tree (read through `first_add_links` from the daemon's `Db`), and with no revision writes no link.
11. **`passkeys::a_web_landing_needs_a_touch_on_its_commit`** (`tests/passkeys.rs`, beside `a_web_landing_needs_a_touch`): a pinned touch on `x`'s tree linked to another change at the same tree does not let a web `LandChange` of `x` through (`VERIFIED_SIGNOFF_REQUIRED`, `missing` `touch`); one linked to `x` at its commit does.
12. **`revert::the_newest_landings_hand_built_revert_needs_a_new_signoff`** (`tests/revert.rs`, beside `the_newest_landings_revert_does_not_land_on_old_evidence` at `:851`): land `w` with alice's linked sign-off and a lint, then `x` the same way; build the revert of `x` by hand (`EditFiles` on `x`'s landed commit restoring the files `x` changed), so its tree is `w`'s landed tree, which carries `w`'s sign-off and lint; propose it. Reason `Policy`, not `Revert`: `review` unsatisfied with `w`'s sign-off in `unbound` (why `no_link`: its first add linked it to `w`), `checks` satisfied by the lint on the tree. On `main` the same test lands (the comment's path).
13. **`cli::policy::tests::renders_unbound`** (`reef-vcs/src/cli/policy.rs`): `render_rules` prints the three `why` lines and `and 2 more` for `unbound_total` 5 with 3 listed.
14. **Web** (`web/src/views/proposal.test.tsx`): "says a sign-off on another diff does not count": an evaluation with one `diff` entry shows the line with the short commit.
15. **API**: the digest test (`reef-api`) passes with the new entry; `evaluation_message` maps `unbound` (a unit test beside the existing mapping tests in `service/policy.rs`).

Existing tests to change (decision 5): every helper listed in "What was verified" stores a person's pass with `revision` empty. Change each to take the change (or its commit) and pass `revision: <commit id>`; for `stacks.rs`, the commit of the member the sign-off is for. Do not weaken an assertion; if a test fails for another reason, stop and report it.

Mutations, each must fail a committed test: count a person's pass by tree again (test 1); compare the link's commit only, not its base (test 2); accept a `NULL` base as equal (test 5); bind only sign-off kinds (test 6); reach down a stack by the top's own diff instead of its exact commit (test 8); read the touch by tree (test 11).

## Threat model rows

New rows (append after S-370 in `docs/threat-model.md`, in number order with R3.18's and R3.36's when they land):

| ID | Threat | Actor | Severity | Description | Mitigation |
| --- | --- | --- | --- | --- | --- |
| S-376 | A sign-off on a tree approves another diff at that tree | The change's agent, or anyone who builds a commit at a reviewed tree | High | A person signs off a change at tree T. The agent rebases it and sets a file back, or builds a revert of a landing by hand, so the commit has tree T again on another base and its own diff reverts the destination's edit; the sign-off counted for it (#477). | Fixed in #477: a person's pass (any kind, a key with actor `human`) on the judged tree counts only when the add that first stored it linked it to this change at the judged commit, or at a commit of it whose parents' tree, recorded at that add, is the judged commit's; others are left out of the input, so no rule, CEL or priority rule sees them, and the evaluation lists them as `unbound`. Applies to the gate, a batch's judgments, the automatic service, `EvaluatePolicy` and simulation. Tests: `earlier::a_signoff_on_the_reviewed_tree_does_not_approve_another_diff`, `earlier::a_signoff_counts_on_a_rewrite_with_the_same_diff`, `earlier::a_persons_require_pass_is_bound_too`, `revert::the_newest_landings_hand_built_revert_needs_a_new_signoff` |
| S-377 | An old sign-off on a stack's top approves a changed member below | The change's agent | High | A person signs off a stack's top; a member below is rebased and set back to its reviewed tree, so the top's tree and own diff are unchanged and its sign-off reached down to a member whose own diff now reverts the destination's edit. | Fixed in #477: a pass on a member above counts for the members below only when its first add linked it to that member at the exact commit the stack lands, which pins every member below as the reviewer saw them. Tests: `stacks::an_old_top_signoff_does_not_reach_a_reverting_change_below`, `stacks::gate_lands_the_signed_prefix` |
| S-378 | The reviewed diff is the first adder's word | Whoever first stores a person's envelope signed elsewhere | Medium | The commit, and so the base, a sign-off binds to is the link the first add wrote, which the signature does not cover. | Partly fixed: `reef evidence add` and the web UI sign and add in one step; a passkey-approved sign-off is refused unless linked to the commit its approval named (ADR 0106), and the base is read from that commit by the daemon. Not fixed: an envelope signed elsewhere without a passkey and stored first by someone else is bound to whatever commit at its tree that person names. A signed base needs a new predicate type (ADR 0055 decision 8), a follow-up. A pass stored with no change counts nowhere. Tests: `earlier::a_signoff_by_tree_alone_counts_nowhere`, `earlier::a_signoff_linked_to_another_change_counts_nowhere`, `passkeys::a_presence_key_links_only_to_the_approved_commit` |
| S-379 | A check's verdict counts for any commit at its tree | The change's agent | Medium | A check's pass binds to the tree, so a commit at a tested tree on another base (a version that reverts the destination's edit, a hand-built revert) passes `[[require]]` rules on the old verdicts, and on a destination whose policy asks for no sign-off, with `[landing] automatic = true`, it lands with no person. | Accepted (#477, decision 2): a check describes the files, executors add checks by tree, and R3.18 reuses them by tree; `behavioral-diff` carries its base (R3.22). A policy that wants a person to look at every change names a sign-off rule, which now binds to the diff (S-376); a change `RevertChange` made needs a person's touch (S-354). Tests: `earlier::a_signoff_on_the_reviewed_tree_does_not_approve_another_diff` (its `checks` rule stays satisfied) |

Rows to change (keep each row's other text; replace or add the sentences given):

- **S-110**: replace "sign-offs and evidence bind to trees (R3.01, R3.07)" with "evidence binds to trees (R3.01) and a person's sign-off to the diff it was given on (#477, S-376)".
- **S-209**: replace "the sign-off is on the exact tree, which holds every change below as proposed, and amending one rebases the top and takes the sign-off away" with "a sign-off reaches down only from the exact commit the stack lands, which pins every change below as the reviewer saw it, so any rewrite of a change below takes it away (#477, S-377)"; add the test `stacks::an_old_top_signoff_does_not_reach_a_reverting_change_below`.
- **S-258**: replace "unless the tree of the commit asked for carries a passing `signoff`" with "unless the commit asked for carries a passing `signoff`, linked to that change at that commit by the add that first stored it (#477),"; add `passkeys::a_web_landing_needs_a_touch_on_its_commit`.
- **S-259**: replace "the daemon lands only a tree so signed (S-258)" with "the daemon lands only a commit so signed (S-258)".
- **S-345**: after "carries from no version", add "A person's pass on the judged tree itself is bound the same way since #477 (S-376), and one stored with no change, or linked to this change only by a later add, counts nowhere."
- **S-346**: replace "Not fixed, and older than R3.48: a sign-off on a tree counts for any commit at that tree, so landing the reverting version itself needs no rule, and a person who signs a stale view after the agent proposed such a version is bound to it." with "Fixed in #477 for the judged commit itself (S-376): a sign-off counts there only when given on a commit of the change with the same parents' tree. A person who signs a stale view is bound to the commit they signed, not to a later commit at its tree." Add test 1.
- **S-354**: add "A revert built by hand is an ordinary change: since #477 any sign-off its policy asks for must be given on its own diff; its checks count by tree (S-379)." Add test 12.

## Documentation

- **ADR 0112 "A person's sign-off binds to the diff it was given on"** (`docs/adr/0112-signoff-binds-reviewed-diff.md`, the README index row). Amends 0055 (decision 1's "two changes with one tree share their evidence" now holds for every object but a person's pass), 0078 (decision 5: reaching down from the exact commit), 0086 (the web landing's touch is on the commit), 0106 (decision 2's "Not guaranteed, and older than this decision" sentence is replaced by this ADR). Context: the issue and both spikes. Decision: decisions 1 to 9 as taken. Consequences: a describe keeps a sign-off, a rebase that changes the base does not unless a `from = "earlier"` rule carries it; sign-offs added without `-r` and pre-upgrade links on rewritten commits need a new sign-off; checks unchanged. Alternatives: the options not taken, with the reasons above. Add one line to 0055, 0078, 0086 and 0106: "Amended by [0112](../../adr/0112-signoff-binds-reviewed-diff.md)."
- **`docs/policy.md`**: line 232's "A sign-off is on one exact tree." becomes "A sign-off counts for the commit it was given on, and for any commit of the change with the same tree and the same parents' tree (the same diff); one added by tree alone counts for none ([Sign-offs bind to a diff](#sign-offs-bind-to-a-diff))." Add that section after "Sign-offs on a stack": the rule, the three `why`s, what is not bound (checks, fails), and what a person sees. Line 236 (stacks): "the sign-offs on the submitted tree of a change" becomes "the sign-offs given on the exact commit of a change being landed". Line 326 ("each a person's act on one exact tree") stays true; add "on one diff". "Upgrading" (`:857`): the upgrade note below.
- **`docs/evidence.md:108`**: after "Without `-r`, it is added by tree alone, as an executor adds it.", add "A person's pass added so counts toward no policy rule: a sign-off binds to the diff of the commit it is linked to ([policy](../../policy.md#sign-offs-bind-to-a-diff))."
- **`docs/landing.md:30`**: "evidence binds to a tree" becomes "evidence binds to a tree, and a person's sign-off to the diff it was given on".
- **`docs/identity.md:192`**: "a touch on the exact tree it lands" becomes "a touch on the exact commit it lands".
- **`docs/proposals.md:77`**: "Evidence and sign-offs bind to trees and do not follow" becomes "Evidence binds to trees and sign-offs to diffs, and neither follows".
- **`docs/design.md:185`**: after "a claim bound to an exact tree hash", add "(and, for a person's sign-off, to the diff of the commit it was given on)".
- **Proto comments** on the new message and fields (above).
- **`CHANGELOG.md`**, Unreleased: under Upgrading, "The daemon's database becomes schema 39 (`0046_evidence_link_base`, #477) the first time this daemon opens it, and serves API revision 66: `PolicyUnboundEvidence`, `PolicyEvaluation.unbound` and `unbound_total`. A person's sign-off now counts only for the diff it was given on: a sign-off added without `-r` (`reef evidence add --envelope` without `-r`) counts toward no rule, and one added before this upgrade counts only on the exact commit it was added for, so a change described or rewritten since needs a new sign-off. An older daemon drops a stored evaluation that lists `unbound`." (Use the schema and revision the merge actually takes.) Under Security: "A sign-off on a tree no longer approves another commit at that tree whose own diff differs, such as one that reverts the destination's fix (#477); a sign-off on a stack's top reaches down only from the commit it was given on; the web landing's touch must be on the commit landed."

## Out of scope

- **Binding checks** to a diff (decision 2 (b) or (c)).
- **A signed base** in the statement (decision 4 (c)).
- **The first-parent tree rule** for hand-built reverts (decision 8 (b)).
- **Backfilling** the base of pre-upgrade links from jj.
- **Showing the diff** on the approval page of `reef evidence add --verified` (it names the commit and tree; S-346 says so). The binding makes the commit the reviewed diff; showing it is a separate change.

## Follow-ups to file

- A signed base: a sign-off predicate type that names the base tree, so the binding is the signer's word, not the first adder's (closes S-378's "Not fixed").
- A `[[require]]` opt-in for diff-scoped checks (`bind = "diff"`), if a policy author asks.
- Hand-built reverts on automatic destinations whose policy asks for no sign-off (S-379), if the user later wants decision 8 (b), which was not taken.

## Risks

- **Every person's pass stored by tree alone stops counting.** Real users sign with the CLI or the web UI, which link; the CHANGELOG says so. A user with a script that runs `reef evidence add --envelope` without `-r` must add `-r`.
- **Test churn.** About ten test files store sign-offs by tree. The changes are mechanical; any test that fails for another reason is a finding, not a helper to adjust.
- **Collisions with R3.18.** R3.18 also reads cached evidence (for ancestors and siblings) and is likely to touch `judge_with` and `service/policy.rs`'s reads. Checks stay tree-bound here, so its reuse of check evidence is unaffected; any path R3.18 adds that reads a person's pass from another tree or commit must go through `bind` (or count no person's pass), and its brief should say so. The second to merge rebases onto the first, takes the next API revision and schema version, and keeps its own migration file number.
- **Proto field numbers with R3.18.** R3.18 also adds fields to `PolicyEvaluation`. This brief takes 14 (`unbound`) and 15 (`unbound_total`) on a base that ends at 13; whichever of the two merges second renumbers its new `PolicyEvaluation` fields to the next free numbers, and its API digest with them.
- **R3.36** shares only slot bookkeeping (revision, schema).

## Acceptance criteria

- Test 1 fails on `main` and passes on the branch; the issue's reproduction is refused with a message naming the reviewed commit.
- A sign-off counts after a describe (test 2) and never through a stack's old top (test 8) or a touch on another change (test 11).
- `reef policy eval`, `reef land`, MCP `land_change`'s message and the web proposal view each say why a person's pass on the tree did not count.
- ADR 0112, the new and changed threat rows, the docs and the CHANGELOG are in the pull request.
- `just preflight`, `just doc`, the full `reef-daemon` and `reef-vcs` suites and `just web-check` pass.

## Verification

```sh
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only cargo test -p reef-daemon --test earlier
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only cargo test -p reef-daemon --test stacks --test passkeys --test revert --test evidence
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only cargo test -p reef-daemon   # the full suite, for the helper changes
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only cargo test -p reef-policy -p reef-vcs -p reef-lib -p reef-api
just web-check
just doc && just preflight
# By hand, on a scratch daemon (its own REEF_STATE_DIR and REEF_SOCKET in a `mktemp -d` directory,
# REEF_CONFIG an empty file) and a scratch repository whose reef-policy.toml has one [[signoff]]:
# propose a change, sign it off with `reef evidence add --kind signoff --result pass --actor human`,
# move main outside Reef, `reef rebase`, set the file main changed back, `reef propose`, then
# `reef policy eval` (prints "not counted: signoff by …, given on …, whose diff differs") and
# `reef land` (blocked; the message names the commit to sign).
```

## Implementer checklist

Read `AGENTS.md`, `CONTRIBUTING.md` and the `justfile` first; where they and this list differ, they win.

- [ ] Run `just free-disk --delete` at the start (AGENTS.md, Disk), and build with `CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only`.
- [ ] Work in a Reef workspace, never in the root checkout: `reef ws create --new-on main --purpose "#477 sign-off binds to its diff"`, and work in the path it prints (`reef here`). The jj CLI does not run inside a Reef workspace; `reef status` and `reef diff` do.
- [ ] Before you bump: read `API_REVISION`, the last `API_DIGESTS` entry and `MIGRATIONS` on `main`; take the next free revision (66 if R3.18 merged first, else 65) and append exactly one digest; the migration file stays `0046_evidence_link_base.sql`, and the schema version is whatever the count becomes.
- [ ] Write test 1 first and see it fail on `main`.
- [ ] One jj change per step of "Order of work". Describe each (`reef describe -m "fix(policy): …"`) with a `Signed-off-by: Your Name <email>` trailer in the same trailer block as any other, then start the next with `reef ws move <workspace> --new-on @`.
- [ ] Clap doc comments: no `[default: …]` and no `<PATH>`-like text (`just doc` fails on them).
- [ ] Before every push: `just doc` and `just preflight` (and `buf format -w` if `buf` is installed), `just web-check`; the full `reef-daemon` suite before the last push.
- [ ] After a push, start a new change before any further edit (`reef ws move <workspace> --new-on @`).
- [ ] Publish with `reef publish` (it pushes to `reef/<change id>` and prints the pull-request command in `next`); the branch name `issue-477-signoff-own-diff` is this ticket's label. Never push to `main`.
- [ ] Open the pull request with `.github/PULL_REQUEST_TEMPLATE.md`'s sections: Ticket (#477, a link to this brief), What changed and why (the decisions as taken, any departure from this brief), the Checklist, and Authorship (the agent's model).
- [ ] Run the thermo-nuclear review round on the pushed head (AGENTS.md, Review) and answer its findings in the pull request.
- [ ] List the friction from using Reef while doing this in the pull request, and file the follow-ups above.
- [ ] Do not touch: the evidence format (`reef-evidence`), the passkey certificate and challenge, `AddEvidenceRequest`, R3.48's `[[transfer]]` evaluation and `given_on`'s rule, R3.47's revert rule, `web/rules.rs`, `remote/rules.rs`, `tools/list`'s bound.
- [ ] Never point a scratch daemon or scratch command at the real repository; pass `--repo` to every scratch command, and kill only the daemons you started.
