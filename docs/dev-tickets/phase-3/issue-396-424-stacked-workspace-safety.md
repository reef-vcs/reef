# Issues #396 and #424: a workspace built on another change keeps its files, and is told when that change moves

Phase 3 · Size L, two pull requests: 1 (S) `issue-396-split-below-stack`, 2 (M) `issue-424-moved-workspace-notice` · Slots: ADR 0117 (written in pull request 1, both halves); API revision 72, schema 41 with migration `0051_base_moves.sql`, threat rows S-407 and S-408 (pull request 2); S-409 to S-411 unused · Fixes: #396, #424 · Builds on: #380/#381 (PR #388, ADR 0092), #344 (ADR 0087), #357 (ADR 0089), #91/#202 (follows), ADR 0018 (divergence), R3.26 (ADR 0110, an undo's dependents), #263 (overlaps in `reef here`) · Interacts with: #383 (the divergent flag), #382

## Context

A Reef workspace can sit on another change: `reef ws create --new-on <commit>` starts a new change on it. Call the lower workspace W1 (or the owner's workspace) and the one built on it W2 (or the reviewer's). Two holes remain.

1. **#396, data loss.** A jj client loads the operation head before W2's last snapshot, then runs `jj split -r <W1's commit>` or `jj rebase -r <W1's commit> -d 'root()'`. Reef's next load merges the two operation heads. jj's merge pairs removed and added commits by change id (`record_rewrites`, jj-lib 0.47.0 `repo.rs:2111`), so it maps W1's commit to the first half of the split (which keeps the change id), or to the moved commit, and rebases W2's snapshot there. ADR 0092's rule counts that rebase, so W2 checks it out: the second half's files, or the files of the commits below that `rebase -r` left, leave W2's disk and commit, and the row says `divergent: false`. ADR 0092's Consequences name this as the known remaining loss.
2. **#424, silent moves.** An owner's workspace W1 is on a pushed change X. A reviewer makes W2 with `--new-on X`. Every snapshot of W1 rewrites X, jj rebases W2's change onto the rewrite, and Reef checks the new files out into W2's directory (#202's follow), so W2's measurements run on code that changes under it. `reef abandon` of X rebases W2 onto X's parent and X's files leave W2. Nothing tells either side. This is by design today: a move Reef writes counts (ADR 0092 decision 5). What is missing is the notice.

The issue's third option for #424, a workspace whose parent's rewrites do not move it, is out of scope: jj cannot keep a visible commit on a hidden parent without making the parent visible again, which makes the owner's change divergent (ADR 0110, "Holding the dependent in place").

### What was verified while writing this ticket

At main `c44287b7` (API revision 71, schema 40, last ADR 0116), jj 0.47.1, on macOS.

- **Both issues reproduce on main, with the real jj CLI and an isolated daemon.** Script and output under "Reproduction" below. #396: after the split race W2 lacks `w/two.txt`; after the `rebase -r` race W2 lacks `README` (the trunk file under the moved change); both rows say `divergent: false`. #424: the reviewer's `x.txt` changed from `v1` to `v2` with the owner's edit, then disappeared with the owner's `reef abandon`; `reef here` in either workspace and `reef abandon`'s answer say nothing about the other workspace.
- **The same in-process.** Three temporary tests in `crates/reef-daemon/tests/snapshots.rs`, built on the existing `stacked_beside_a_client` helper with `keep_branch`: a split helper that writes what jj 0.47.1 writes (below), and the existing `rebase_last_onto_root`. Both races lose files as above. A split in one operation is followed onto the second half and keeps every file, as ADR 0092 says.
- **What jj 0.47.1's `jj split -r X <paths>` writes** (checked in a scratch repository with `jj op show`): the first half keeps X's change id; the second half gets a new change id; both are recorded as made from X; X's children are rebased onto the second half. `jj rebase -r X -d 'root()'` keeps X's change id for the moved commit and rebases X's children onto X's parent.
- **A spike fixes #396** (the rule in "Pull request 1", about 25 lines in `merged`). With it: both race tests keep every file and diverge, in-process and with the real jj CLI; a `jj describe` and a `jj restore` below, by a client that loaded after W2 existed, are still followed; `reef-lib`'s `jj_workspace` (61 tests) and `jj_reads` (21) and `reef-daemon`'s `snapshots` (50, beside the temporary ones) and `history` (10) pass unchanged. Two variants failed and are why the rule reads as it does. Comparing the parents' commit ids, as the issue suggests, fails #344's `a_clean_workspace_follows_a_merge_of_three_heads_that_rebased_its_snapshot_twice`: no single head has the parents a three-way merge builds. Comparing the parents' change ids without leaving out the head that kept the snapshot passes the suites but still loses the files with the real CLI: Reef's own head has W2 on W1's old commit, which has the same change id as the first half. The spike was reverted; nothing of it is in this change.
- **#424's "next" command works on a hidden commit.** `reef diff --from <W2's commit before the moves> --summary` in W2 printed `D x.txt` after the abandon. `reef rebase -s --onto <the hidden pushed commit>` is refused (`commit … is hidden; rebasing it would make it visible again`), so the notice cannot offer "go back".

### Reproduction

Build with `CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only cargo build -p reef-vcs -p reef-daemon --bins`. Run each script from a shell where `B` is the checkout's `target/debug`. Each starts its own daemon on a state directory and socket under `$TMPDIR` and kills only that daemon. Never point `REEF_SOCKET` at the default socket. Note that `reef` autostarts a daemon for whatever `REEF_STATE_DIR` and `REEF_SOCKET` say if none answers, so keep both exported for every `reef` call, and kill any daemon it reports starting.

```sh
# #396. SCENARIO=split or rebase-r (the races); split-one-op for the counter-case.
T=$(mktemp -d "$TMPDIR/reef396.XXXX"); export REEF_STATE_DIR=$T/state REEF_SOCKET=$T/reef.sock REEF_OUTPUT=json
mkdir -p $REEF_STATE_DIR; $B/reef-daemon >$T/daemon.log 2>&1 & DPID=$!; trap 'kill $DPID' EXIT
until [ -S $REEF_SOCKET ]; do sleep 0.2; done
mkdir $T/repo && cd $T/repo && git init -q -b main && echo base > README && git add README && git -c user.name=t -c user.email=t@t commit -qm base
j() { python3 -c "import sys,json; d=json.load(sys.stdin); print(d[sys.argv[1]])" "$1"; }
W1=$($B/reef ws create --owner alice | j path); W1ID=$(basename $W1)
mkdir -p $W1/w && echo one > $W1/w/one.txt && echo two > $W1/w/two.txt && $B/reef ws snapshot $W1ID >/dev/null
LOWER=$($B/reef ws inspect $W1ID | j commit_id)
W2=$($B/reef ws create --owner alice --new-on $LOWER | j path); W2ID=$(basename $W2)
mkdir -p $W2/w && echo b > $W2/w/b.txt && $B/reef ws snapshot $W2ID >/dev/null
H0=$(jj op log -n1 --no-graph -T id --ignore-working-copy)      # the client loads here
echo c > $W2/w/c.txt && $B/reef ws snapshot $W2ID >/dev/null      # Reef snapshots W2 after
jj --at-op $H0 --ignore-working-copy split -r $LOWER -m first-half w/one.txt   # or: rebase -r $LOWER -d 'root()'
$B/reef ws snapshot $W2ID >/dev/null                              # Reef merges the two heads
ls $W2 $W2/w; $B/reef ws inspect $W2ID | python3 -c "import sys,json; d=json.load(sys.stdin); print(d['divergent'], d['attention'])"
```

Observed on main: split, `README w/one.txt w/b.txt w/c.txt`, no `w/two.txt`, `False None`; rebase -r, no `README`, `False None`. `jj log` shows two visible commits of W2's change (the merge's rebase and the client's), which the row does not reflect (see Out of scope). With the spike: every file, `True divergent`.

```sh
# #424, same daemon setup as above.
WO=$($B/reef ws create --owner alice | j path); WOID=$(basename $WO)
echo v1 > $WO/x.txt && $B/reef ws snapshot $WOID >/dev/null && (cd $WO && $B/reef describe -m 'pushed change' >/dev/null)
PUSHED=$($B/reef ws inspect $WOID | j commit_id)
WR=$($B/reef ws create --owner bob --purpose review --new-on $PUSHED | j path); WRID=$(basename $WR); R0=$($B/reef ws inspect $WRID | j commit_id)
echo v2 > $WO/x.txt; sleep 2; cat $WR/x.txt                        # v2: the reviewer's files followed
(cd $WR && $B/reef here -o text); (cd $WO && $B/reef here -o text)  # neither mentions the other
(cd $WO && $B/reef abandon @); sleep 2; ls $WR                     # x.txt is gone
(cd $WR && $B/reef diff --from $R0 --summary -o text)              # D x.txt
```

## Root cause

**#396.** ADR 0092 decision 4 reads a merge's rebase as a decision when the merged heads recorded the new parent as made from the old one (`rewrote`, `crates/reef-lib/src/jj/snapshot.rs:1866`, through `recorders`, `:1795`, and `made_from`, `:1814`). The head that split or moved W1's commit recorded both halves, or the moved commit, as made from it, so that test passes. But the merge did not follow that head's decision: the head put W2's commit on the second half, or on W1's old parent; the merge's own pairing by change id (jj-lib `repo.rs:2111`) put it on the first half, or on the moved commit. Nothing compares the two. `merged` (`snapshot.rs:1742-1765`) builds the move from the merge's predecessors alone (`origins`, `:1771`), and `came_from` (`:1491`, the count at `:1511-1512`) counts it, so a clean W2 checks the merge's commit out (`begin_snapshot`, `:1096`). A busy W2 is not affected: `followed` drops merged moves (`:1390`), so its edits are carried by nothing and it diverges already.

**#424.** Two paths move W2 for W1's writes, and neither records anything about W2:

- A snapshot of W1 commits, and `Manager::moved_by` (`crates/reef-daemon/src/workspace/snapshot.rs:741`) lists the other workspaces whose working-copy commit its rebase of descendants moved; `follow_moved` (`:772`, called at `:638`) snapshots each, which checks the new tree out. `moved_by` knows the writer, the moved workspace, and both commits, and drops them.
- An explicit write (`DescribeChange`, `AbandonChange`, `RebaseChange`, `EditFiles`, and `PublishChange`'s describe, all through `write_change`, `crates/reef-daemon/src/service/changes.rs:831`) runs `Manager::rewrite`; its step 5, `follow` (`crates/reef-daemon/src/workspace/rewrite.rs:520`, called at `:442-443`), knows every moved working copy (`moved_copies`, `:717`) and returns only their ids, which `reconcile_divergence` uses. No response field carries them (`abandon_change`, `changes.rs:402-422`, answers the abandoned commit and the operation).

`GetWorkspace` (`crates/reef-daemon/src/service/workspaces.rs:667-687`) and `GetStatus` read nothing about who moved the workspace, and `reef here` (`crates/reef-vcs/src/cli/here.rs`) has nothing to print.

## Decisions (taken 2026-12-12)

The user took every recommendation on 2026-12-12. The options not taken stay as the record; the rest of the brief follows the decisions.

**Decision 1. What a write that moves another workspace does (#424).**

- **(a) Decided by the user on 2026-12-12 (as recommended): tell, never refuse.** The moved workspace gets a notice (decision 2). The writer is told twice: `reef here` and `GetWorkspace` for W1 list the active workspaces built on its change, with ids and owners, before any edit; and the answer of every explicit write lists the workspaces it moved, with ids, owners and both commits, as it happens. *Trade-off:* the move still happens. The abandon still takes X's files from W2 (it says so and names the `reef diff` that shows it).
- **(b) Not taken: refuse explicit writes that would move another workspace,** unless the request sets `move_others` (`--move-others`). A snapshot cannot be refused (the files are already written), so it is recorded as in (a). *Trade-off:* "before it happens" for abandon, describe, rebase and edit. Adds a request field on four RPCs, a reason constant, a CLI flag and an MCP parameter, and agents learn one more refusal. Every stack an agent builds for itself meets it too, unless decision 3 narrows whom it covers. About 150 more lines and 4 more tests.
- **(c) Not taken: the moved side only.** The notice of decision 2, and nothing for the writer. *Trade-off:* smallest (no response fields, no list on W1), but the owner never learns that a reviewer sits on its change, which is half of what #424 asks.

**Decision 2. How the moved workspace shows it.**

- **(a) Decided by the user on 2026-12-12 (as recommended): a `base_move` field and a line,** in `GetWorkspace`, `GetStatus` and `ListWorkspaces`, printed by `reef here` (in its hint, as #263's overlap is), `reef status` and `reef ws inspect`, with the command `reef diff --from <commit before the first move> --summary`. `next` stays the step's. Attention and the step are unchanged. *Trade-off:* visible wherever an agent looks, blocks nothing, and does not hide or get hidden by `divergent`.
- **(b) Not taken: a new `Attention` value, `ATTENTION_BASE_MOVED`.** `reef ws list` and the web's Workspaces page show it with no other change. *Trade-off:* `Workspace.attention` holds one value, so a divergent workspace hides the notice or the notice hides `divergent`; the details still need (a)'s field.
- **(c) Not taken: a new step, `CHANGE_STEP_BASE_MOVED`,** ranked above `WORK`, whose `next` is the diff. *Trade-off:* the agent cannot miss it, but its normal next step is hidden until the notice ends, which then needs decision 4 (b).

**Decision 3. Whom it covers.**

- **(a) Decided by the user on 2026-12-12 (as recommended): any other workspace.** A move counts when an operation recorded for another Reef workspace, or for no workspace (a `--repo` write, a person on the web), moved this workspace's change onto a new parent. *Trade-off:* an agent's own stack (W2 on W1, one agent) gets notices too, one line coalesced per writer. No guess about who is who.
- **(b) Not taken: only when the two workspaces' `owner` strings differ.** *Trade-off:* quieter for one agent's stack, but the default owner is `<user>@<host>`, the same for every agent on a machine, so #424 as dogfooded would likely go unnoticed.
- **(c) Not taken: only for another agent by R3.26's rule** (the same identity and non-empty declared client session is the same agent). *Trade-off:* reuses a rule the code has, but needs provenance on, and a main session and its subagents share a client session: the reproduction above, run from one Claude Code session, has both workspaces with the same identity and client session, so (c) would say nothing.

**Decision 4. What ends the notice.**

- **(a) Decided by the user on 2026-12-12 (as recommended): the moved workspace's own decision about its base, or its end.** The notice ends when a write that names the moved workspace moves its change (`reef rebase`, `reef ws move`), when its change is abandoned, or when it is released or reclaimed. A later move by anyone updates it (the count, the latest operation, the latest commit; the first commit is kept). *Trade-off:* no new RPC; a reviewer who accepts the new base sees the line until it releases the workspace.
- **(b) Not taken: an explicit acknowledgement:** `reef here --ack` over a new WRITE RPC `WorkspaceService.AcknowledgeBaseMove`. *Trade-off:* the line goes away when read, but it adds an RPC, a `remote/rules.rs` row, an MCP tool or a `NOT_TOOLS` entry, and its bytes in `tools/list`.
- **(c) Not taken: the moved workspace's next snapshot that records an operation.** *Trade-off:* no new RPC, but an agent that keeps writing without running `reef here` never sees it.

## Decided in this brief

- **#396's rule** (pull request 1). A merge's rebase of a workspace counts only when a merged head that moved the workspace has it on parents of the same changes. Why change ids: a three-way merge builds parents no head has (#344's three-head test), and the split and `rebase -r` cases differ from a describe, a restore or an amend exactly in which change the head put the workspace on. Why leave out a head that kept the workspace's last snapshot: that head has the workspace on the old commit of the change below, which shares a change id with the first half of a split and with the moved commit of a `rebase -r`.
- **A merged head that never had the workspace.** When the client loaded before the workspace existed, no head moved it, so no head agrees and the workspace diverges. For a `jj describe` below nothing changes: the merge's commit has the workspace's own files, and that arm (`snapshot.rs:1081-1088`) never asks `came_from`. For a files-changing rewrite below, such as `jj restore -c <W1> <path>`, the workspace now keeps the files and diverges where main followed and dropped them. That is conservative and loses nothing. The spike showed both.
- **#396 needs no API, schema or threat-model change.** It is a rule inside `reef-lib`.
- **One ADR, 0117, written in pull request 1, for both halves.** `docs/adr/README.md` allows an accepted ADR only a status change afterwards, and the ticket has one ADR slot. ADR 0117 records #396's rule as decision 1 and #424's design, as the user decided it above, as decisions 2 to 5, which say they are implemented by pull request 2. ADR 0092's status line becomes "accepted (amended by 0117)" in pull request 1. Pull request 2 does not edit ADR 0117.
- **Excluded writes.** A landing's carry (R3.11) and an undo (R3.26, which marks its dependents with its own record) record no base move. A move inside one change (ADR 0018: two workspaces on one change) is not a base move. Another jj client's move is not recorded (it names no workspace; ADR 0092 already keeps the files or follows a decision).

## Pull request 1: `issue-396-split-below-stack` (S)

### The rule

In `merged` (`crates/reef-lib/src/jj/snapshot.rs:1742`), after reading `now` and checking that no head kept it:

1. `from` = `origins(op, &now)` (already computed for the moves).
2. `below(c)` = the change ids of commit `c`'s parents, sorted (a multiset: a merge commit's two parents of one change count twice).
3. The rebase **agrees** when some parent operation of `op` (the merged heads, from `log.ops`, read with `commits.at`) has, for the workspace, a commit `h` with `h ∉ from` and `below(h) == below(now)`.
4. When it does not agree, `merged` returns no move for it. The doc comment says why: the merge followed its own pairing by change id, not a decision any head made about the workspace. With no move, `leads` cannot reach the view's commit, `came_from` is false, and the snapshot takes ADR 0018's fourth arm (`snapshot.rs:1115`): the row is divergent and the directory stays.

`merged` needs the store: pass `self.repo` from `Walk::moves` (`:1981-1983`). Nothing else changes: `rewrote` still judges an agreeing move, so a merge over an abandon, a revert or an import of a branch deleted or moved back still diverges (the head agrees: it put the workspace on W1's parent too, and `rewrote` refuses it). `followed`, `reefs_move`, `came_from` and `recorders` are unchanged.

Cost: only for a merge whose rebase made the workspace's commit. It reads `now` and its parents, and each merged head's commit for the workspace and its parents, from jj's commit cache: under 10 commit reads for a two-head merge. No change to a snapshot that loads no merge.

### Tests (pull request 1)

All in `crates/reef-daemon/tests/snapshots.rs` unless named. Add a `split_last` edit beside `rebase_last_onto_root` that writes what jj 0.47.1's `jj split -r <last> w/one.txt` writes: the first half is `rewrite_commit(last)` with `last`'s tree minus `w/two.txt` (`jj_lib::rewrite::restore_tree` from the parent's tree with a `FilesMatcher` on `w/two.txt`); the second half is `rewrite_commit(last)` on the first half with `generate_new_change_id()` and `last`'s tree; then `set_rewritten_commit(last, second)`. Tests 1 and 2 call `stacked_beside_a_client` and `stack.snapshot` directly and assert the upper workspace only: `keeps_beside_a_client` also asserts that the lower workspace diverges, which this ticket did not check for a split or a `rebase -r` (the split moves W1's working copy to the second half, a new change). Record W1's row in the pull request.

1. `a_stacked_workspace_keeps_the_change_below_over_a_split_beside_its_snapshot`: `stacked_beside_a_client(…, keep_branch, "split commit", split_last)`, then both snapshots; W2 keeps `w/one.txt`, `w/two.txt`, `w/b.txt`, `w/c.txt` on disk and in its commit and is divergent. Fails on main at `w/two.txt stays on disk`.
2. `a_stacked_workspace_keeps_the_change_below_over_a_rebase_of_it_beside_its_snapshot`: the same with `rebase_last_onto_root`; W2 also keeps `README`. Fails on main at `README stays on disk`.
3. `a_stacked_workspace_follows_a_split_of_the_change_below`: `split_last` in one operation (`another_client`); W2 is on a commit whose parent is the second half, has every file, and is not divergent. Passes on main and after.
4. `a_stacked_workspace_follows_a_restore_below_beside_its_snapshot`: the client restores `w/two.txt` out of W1's last snapshot (`rewrite_commit` with the parent's `w/two.txt`), loaded before W2's last snapshot; W2 follows, `w/two.txt` leaves, not divergent. Passes on main and after (the head moved W2 and agrees).
5. `a_workspace_created_beside_a_restore_below_keeps_its_files`: the client loads the head before W2 is created; W2 is created on W1's last snapshot and snapshots `w/b.txt`; the client then commits the restore of test 4. W2 keeps `w/two.txt` and is divergent. On main it follows and `w/two.txt` leaves: ADR 0092 counts the restore. (This case was run with the real CLI on the spike only.)
6. Unchanged and passing: every `stacked*`, `keeps_beside_a_client` and `assert_follows_the_amend` test, and in `reef-lib` `tests/jj_workspace.rs` #344's merge tests, among them `a_clean_workspace_follows_a_merge_that_rebased_its_snapshot`, `a_clean_workspace_follows_a_merge_of_three_heads_that_rebased_its_snapshot_twice` and `a_clean_workspace_keeps_its_snapshot_over_an_older_rebase`.
7. Mutations, each run once and recorded in the pull request: compare parent commit ids instead of change ids, and the three-head test fails; drop `h ∉ from`, and tests 1 and 2 fail; return the move whatever the agreement (main), and tests 1, 2 and 5 fail.
8. By hand: the #396 script above with the branch's `reef-daemon`, for `split`, `rebase-r` and `split-one-op`, and the same with `jj --at-op $H0 describe -r $LOWER -m x` (followed, not divergent). Paste the output into the pull request.

### Docs (pull request 1)

- ADR 0117, "A workspace's base moves: merges follow a head's decision, and a moved workspace is told", amends ADR 0092 decision 4. Decision 1 is the rule; Consequences: the two cases of ADR 0092's last-but-one Consequences bullet now keep every file and diverge; the created-after-load case; a busy workspace is unchanged. Decisions 2 to 5 are #424's, as the user decided them on 2026-12-12. ADR 0092's status and the README index row become "accepted (amended by [0117](../../adr/0117-a-workspaces-base-moves.md))".
- CHANGELOG Unreleased, under Fixed: "A workspace stacked on another change no longer loses files when another jj client that loaded the repository before the workspace's last snapshot splits the change below (`jj split`) or moves it (`jj rebase -r`): the workspace keeps every file and is marked divergent (#396)."
- `docs/dev-tickets/phase-3/README.md`: a ticket row (`#396, #424`, this file, L, depends on #380/#381 and R3.26, unblocks none listed).

## Pull request 2: `issue-424-moved-workspace-notice` (M)

Follows decisions 1 (a), 2 (a), 3 (a) and 4 (a), taken by the user on 2026-12-12.

### The record: schema 41

Migration `crates/reef-daemon/src/db/migrations/0051_base_moves.sql`, added to `MIGRATIONS` in `crates/reef-daemon/src/db/mod.rs` (schema 41). One table, `workspace_base_moves`, one open row per moved workspace, keyed by `workspace_id` (deleted with the workspace's row, as other per-workspace tables are; follow their foreign-key pattern):

| Column | Meaning |
| --- | --- |
| `repo_id`, `workspace_id` | The moved workspace. |
| `by_workspace_id` | The workspace the moving operation was recorded for; NULL when it named none. |
| `by_owner` | That workspace's owner, else the operation's recorded agent (`reef.agent`), else empty. Untrusted text, at most 256 bytes. |
| `kind` | The moving operation's `OperationKind` (`SNAPSHOT`, `DESCRIBE`, `ABANDON`, `REBASE`, `EDIT`). |
| `operation_id` | The latest moving operation, full hex. |
| `below_change_id` | The change below whose write moved it: the snapshot's change, or the write's target change. |
| `from_commit_id` | The moved workspace's commit before the first move. Kept on later moves. |
| `to_commit_id` | Its commit after the latest move. |
| `moves` | How many moves since the row opened. |
| `first_at`, `last_at` | When. |

Upsert: a new move into an open row keeps `from_commit_id` and `first_at`, and replaces the rest, `moves + 1`. One indexed write per moved workspace. A backup copies it (ADR 0020); GC needs nothing beyond the cascade.

### Where it is recorded

Both paths call one function, `crate::workspace::base_moves::record(&Db, BaseMove)`, after the move is in the view and never on the repository thread:

- **A snapshot.** `Manager::moved_by` (`workspace/snapshot.rs:741`) keeps, for each workspace it returns, the before and after `WorkingCopy` (already read by `moved_working_copies`, `reef-lib/src/jj/rewrite.rs:372`). `follow_moved` (`:772`) records each in its spawned task, before the follow's snapshot, with `kind = SNAPSHOT`, the writer's id and owner from its in-memory entry, the snapshot's operation and change.
- **An explicit write.** `Manager::rewrite`'s `follow` (`workspace/rewrite.rs:520`) records each moved, locked workspace other than the named one whose change is not the write's target change, and returns the moved list as `Vec<MovedWorkspace>` in `Rewritten` (today it returns ids only). Writes of kind `Undo` and `Land` record nothing. A workspace the write moved without locking it (logged at `:536-543`) is recorded from `moved_copies` the same way, so no move is missed.

Cleared (`base_moves::clear`) when a write that names the moved workspace moves its change (`RebaseChange` and `MoveWorkspace` with that workspace), when `AbandonChange` abandons its change, and on release and reclaim. Each is one `DELETE` by key in the existing write's path.

### The API: revision 72

`crates/reef-api/proto/reef/api/v1/workspaces.proto`:

```proto
// Another write moved this workspace's change onto a new parent (#424):
// the latest such move, and how many since the notice opened. Ends when this
// workspace's own write moves its change, its change is abandoned, or it is
// released.
message BaseMove {
  string by_workspace_id = 1;   // empty: the write named no workspace
  string by_owner = 2;          // untrusted text
  OperationKind kind = 3;
  string operation_id = 4;
  string below_change_id = 5;
  string from_commit_id = 6;    // before the first move
  string to_commit_id = 7;      // after the latest
  uint32 moves = 8;
  google.protobuf.Timestamp first_at = 9;
  google.protobuf.Timestamp last_at = 10;
}

// An active workspace built on another workspace's change (#424).
message WorkspaceAbove {
  string workspace_id = 1;
  string owner = 2;             // untrusted text
  string commit_id = 3;
}

// A workspace a write moved (#424).
message MovedWorkspace {
  string workspace_id = 1;
  string owner = 2;
  string from_commit_id = 3;
  string to_commit_id = 4;
}
```

- `Workspace.base_move = 35`: set by `GetWorkspace`, `GetStatus` (one workspace) and `ListWorkspaces`; unset at an operation.
- `Workspace.workspaces_above = 36` (at most 10, newest first) and `Workspace.workspaces_above_count = 37`: set by `GetWorkspace` and `GetStatus` at head for an active workspace: the other active workspaces of the repository whose working-copy commit descends from this workspace's (one `index().is_ancestor` per other active workspace; no revset over the whole graph).
- `repeated MovedWorkspace moved_workspaces` on `DescribeChangeResponse`, `AbandonChangeResponse`, `RebaseChangeResponse`, `EditFilesResponse` and `PublishChangeResponse` (its describe), at the next free field number of each.
- `API_REVISION = 72` and a 72nd `API_DIGESTS` entry in `crates/reef-api/src/lib.rs`. No RPC is added, so `remote/rules.rs`, `NOT_TOOLS` and the `tools/list` budget are untouched. Regenerate the Python and TypeScript SDKs and `reef schema`'s outputs as the API checklist says.

### What the clients print

- `reef here` (`crates/reef-vcs/src/cli/here.rs`): beside `overlap_hint` (`:203`), `base_move_hint` appends to the hint: "Workspace 4975… (alice) moved this change 3 times since 18:49 (last: abandon of change qwkr…, op e1d0…); see what changed under you: reef diff --from 2ff00516… --summary". The brief JSON type (`:815-908`) gains `base_move` and `workspaces_above`. For W1: "Built on this change: dc59… (bob). Editing or abandoning it moves them."
- `reef status` (`render_vcs.rs`): a `Base moved:` line and a `Built on by:` line, the same text.
- `reef abandon`, `reef describe`, `reef rebase` and `reef publish`: one `moved:` line per moved workspace, "moved workspace dc59… (bob) from 2ff0… to 22e1…"; JSON carries `moved_workspaces`. `EditFiles` has no CLI command; MCP's `edit_files` returns the field.
- MCP: `get_workspace`, `get_status` and the write tools return the new fields with no schema change of their own.
- Owners are printed as `Overlap.owner` is (`render::overlap_who`, `crates/reef-vcs/src/cli/render.rs:300`): as given. Create already refuses an owner with control characters or over 256 bytes (`workspace/create.rs:124-135`).

### Tests (pull request 2)

In a new `crates/reef-daemon/tests/base_moves.rs` unless named. Each sets up W1 (owner `alice`) with `x.txt = v1`, described, and W2 (owner `bob`) `--new-on` W1's commit.

1. `a_snapshot_below_tells_the_workspace_built_on_it`: write `x.txt = v2` in W1 and wait for the follow; W2's directory has `v2`; `GetWorkspace(W2).base_move` names W1, `alice`, `SNAPSHOT`, W1's change, W2's first commit as `from`, its current commit as `to`, `moves = 1`.
2. `repeated_moves_keep_one_notice_and_its_first_commit`: three edits in W1; `moves = 3`, `from` unchanged, `to` is W2's current commit.
3. `an_abandon_below_names_the_moved_workspace_in_its_answer`: `AbandonChange` of W1's change; the answer's `moved_workspaces` is W2 with `bob` and both commits; W2's `base_move.kind` is `ABANDON`; `x.txt` is gone from W2 (the follow is unchanged).
4. `the_writer_sees_who_is_built_on_its_change`: before any edit, `GetWorkspace(W1).workspaces_above` is W2 with `bob`, count 1; after W2 is released, empty.
5. `a_workspaces_own_rebase_ends_its_notice`: after test 1's move, `RebaseChange` naming W2 onto trunk; `base_move` is unset. Also on release: the row is gone.
6. `an_undo_or_a_landing_records_no_base_move`: an undo of W1's snapshot (R3.26 marks W2 with `undone_operation`) and a landing of W1's change with W2 carried leave `base_move` unset.
7. `one_agents_stack_is_told_too`: W1 and W2 with the same owner; a W1 snapshot sets W2's notice (decision 3 (a)).
8. `a_workspace_on_the_same_change_gets_no_notice`: `reef ws create --change` of W1's change, a write in W1; the second workspace adopts or diverges as today and has no `base_move` (ADR 0018).
9. `crates/reef-vcs/tests/cli.rs`: `here_prints_who_moved_the_change_below` (the hint names W1, `alice`, and the `reef diff --from … --summary` command), `abandon_prints_the_workspaces_it_moved`, `here_prints_who_is_built_on_the_change`.
10. `crates/reef-daemon` database tests: migration `0051` applies to a schema-40 database and the upsert keeps `from_commit_id` (`db::base_moves::tests::an_upsert_keeps_the_first_commit`).
11. `reef-api`: the digest test passes with 72 entries.

### Threat model rows (pull request 2)

- **S-407, a write moves another holder's workspace without a word.** Actor: an agent, a `write` token, a person on the web. Impact: Medium (another agent tests, reviews or lands on code that changed under it). Status: mitigated in #424; the move still happens; the moved workspace's notice and the writer's answer name the operation, the writer's workspace and owner; another jj client's move is not covered (ADR 0092 keeps files or follows a decision). Tests: `base_moves::a_snapshot_below_tells_the_workspace_built_on_it`, `base_moves::an_abandon_below_names_the_moved_workspace_in_its_answer`.
- **S-408, a misleading owner in a notice.** Actor: whoever created the writer's workspace (`--owner` is free text). Impact: Low. Status: accepted, as for `Overlap.owner`: the owner is the creator's word (one uid is one trust domain, ADR 0027), without control characters and at most 256 bytes (refused at create); the workspace id and the operation id are the facts, and `reef op show <operation>` names what recorded it. Tests: `base_moves::a_snapshot_below_tells_the_workspace_built_on_it` (the owner shown is the writer's workspace row's, not the request's agent).

### Docs (pull request 2)

- `docs/quickstart.md`, beside "Two workspaces can edit the same change" (`:228`): a paragraph "A workspace on another's change" with `--new-on`, what follows, the notice, and the `reef diff` command.
- CHANGELOG Unreleased, under Upgrading: "The daemon's database becomes schema 41 (`0051_base_moves`, #424) the first time this daemon opens it, and serves API revision 72: `BaseMove`, `Workspace.base_move`, `WorkspaceAbove`, `Workspace.workspaces_above` and `workspaces_above_count`, `MovedWorkspace` and `moved_workspaces` on the describe, abandon, rebase, edit and publish answers." Under Added: the notice, in one sentence.
- README "Phase 3 so far": one sentence.
- `reef guide` and the MCP instructions are at their byte budgets and are unchanged.

## Order of work

1. Pull request 1: test 1 and test 2 first, failing on main; the rule; tests 3 to 5; the mutations; the by-hand run; ADR 0117 with every decision as the user took it on 2026-12-12, ADR 0092's status, the ADR index, CHANGELOG. Merge.
2. Pull request 2, from main after pull request 1: the migration and `db::base_moves`; recording in `follow_moved` and `follow`; tests 1 to 3, 6 to 8; clearing; test 5; the API fields and revision; `GetWorkspace`, `GetStatus`, `ListWorkspaces` and the write answers; test 4; the CLI and tests 9; SDK and schema regeneration; threat rows, docs, CHANGELOG.

## Performance

The watcher and snapshot paths are hot; neither pull request adds work to a snapshot that moves no other workspace.

- Pull request 1: work only for a merge of operation heads whose rebase made a workspace's commit, which needs another jj client racing a Reef snapshot. Under 10 cached commit reads per such merge.
- Pull request 2: `moved_working_copies` already runs on every committed snapshot. Recording is one SQLite upsert per moved workspace, in `follow_moved`'s task (off the repository thread and the scan permit). Reads add one keyed row read to `GetWorkspace`, `GetStatus` and `ListWorkspaces` (one query for the page), and `workspaces_above`'s `is_ancestor` checks, one per other active workspace of the repository. Add a case to the `status` bench (`crates/reef-daemon/benches/status.rs`), `index_clean_built_on`: `index_clean` with 20 other active workspaces, one of them built on this workspace's change and carrying a notice. Its mean must stay within 5% of `index_clean_open_changes`; record both in `docs/benchmarks.md`. If it does not, compute `workspaces_above` only for `GetWorkspace`, which `reef here` reads.

## Acceptance criteria

- On main, tests 1 and 2 of pull request 1 fail; on its branch they pass, and the #396 script keeps every file and marks W2 divergent for `split` and `rebase-r`, with the real jj 0.47.1 CLI.
- Every existing `reef-lib` and `reef-daemon` merge and stacked test passes unchanged.
- After pull request 2, the #424 script prints, in W2's `reef here`, who moved its base, how many times, and a `reef diff` command that shows `x.txt`'s change; W1's `reef here` names W2 and `bob` before any edit; `reef abandon` names W2.
- `API_REVISION` is 72 and equals the number of `API_DIGESTS` entries; the schema is 41.
- ADR 0117, the ADR index, S-407 and S-408, the docs and the CHANGELOG are in.
- `just preflight` and `just doc` pass, with the full `reef-lib`, `reef-daemon`, `reef-vcs` and `reef-api` suites.

## Out of scope and follow-ups

- **A workspace's divergent flag after a followed merge.** After any merge over a rewrite below, the client's own rebase of the stacked workspace's older commit stays visible, so jj counts two commits of its change while the row says `divergent: false` (seen above for the describe, split and `rebase -r` races). That is #383's question (the flag is a mark, not a count). Not changed here.
- **A pinned review workspace** (#424's third option): not possible without making the owner's change divergent (ADR 0110). A follow-up could start the review on `jj duplicate`'s copy; file it if reviewers ask.
- **Another jj client's move of the base** gets no notice: it names no workspace. ADR 0092 keeps the files where nobody decided.
- **`jj parallelize` of the change below through a merge** (#396 names it): untested; the rule covers it when the head put the workspace on a change other than the merge's. Add a test if it shows up.
- **The web's Workspaces page** shows `base_move` since #530; it does not show `workspaces_above` yet.
- #382 is unchanged.
