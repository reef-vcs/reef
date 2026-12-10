# Issues #476, #459, #449: hardening before RX.02

Phase 3 · Size M in total, three pull requests (A: #459, S, API revision 69; B: #449, S; C: #476, M, ADR 0115) · Threat rows S-391 to S-393; S-394, S-395, schema 40 and migration `0048_*` unused · Fixes: #476, #459, #449 · Builds on: R3.06 (reference executor, ADR 0060), R3.22 (behavioral diffs, ADR 0105), R3.27 and R3.28 (assignments, takeover, go-ahead, ADR 0068 and 0082), R3.12 and R3.32 (instructions, help requests, ADR 0069), R3.21 and #458 (declared actor under a harness, ADR 0096), R1.20 (stores), #447 (orphan release) · Unblocks: RX.02 · Branches: `issue-459-release-actor`, `issue-449-orphan-store-mounts`, `issue-476-seatbelt-mark`

## Context

RX.02 reviews evidence and identity. Three open bugs sit in what it reads, and each has a known fix:

- **#459.** `ReleaseConflictRequest`, `UpdateInstructionRequest` and `WithdrawHelpRequestRequest` carry no `actor`, so a coding agent that sets no `REEF_AGENT` is recorded as a person on those calls. On a release of a person's takeover that records a person's go-ahead. #458 (merged as #460) fixed the sibling calls that already had an `actor` field.
- **#449.** A workspace with no loaded entry (its repository directory is gone, #428) that still has read-only bind-mounted stores is released, and its directory and mounts stay behind.
- **#476.** On Seatbelt and `[sandbox] kind = "none"`, a process a check starts that calls `setsid()` and `chdir("/")` escapes `run::kill_group` and `run::sweep` and outlives the job. Until it is fixed, Seatbelt executors claim no `behavioral-diff` job and keep no base outcome (S-341).

## Decisions (taken 2026-12-10)

The user took every recommendation on 2026-12-10. The options not taken stay as the record; the rest of the brief follows the decisions and offers no alternative. Every fact the options depend on was measured (below).

1. **An agent's release of a person's takeover (#459).** *Decided (as recommended):* (a) **refuse it** with a new reason `RELEASE_NEEDS_PERSON`, as `take` and `allow` refuse an agent; `reef conflict release --actor human` is the override for a person whose shell carries a harness's variables. *Why:* R3.27 decision 6 says a takeover is given back "from the person who took it"; recording the actor alone (the issue's fix) removes the go-ahead but the release still succeeds, so an agent still undoes a person's takeover and, on a `land` or `approve` tier, claims the conflict next (`may_claim`, `assign/mod.rs:2070-2075`, refuses only a blocked assignment). *Not taken:* (b) let it through, recorded as `agent`, with no go-ahead (the issue's fix): no new reason, but the takeover is not a person's to keep.
2. **`kind = "none"` (#476).** *Decided (as recommended):* (a) **leave it uncontained**: it still claims no `behavioral-diff` and keeps no base outcome; the docs already require a throwaway machine. *Why:* `none` is chosen where no sandbox applies (a container, a VM, a sandboxed harness), the fix below needs Seatbelt's sandbox as the mark, and bubblewrap already covers Linux. *Not taken:* (b) a per-check Linux reaper for `none` (`prctl(PR_SET_CHILD_SUBREAPER)` in a helper process between the executor and the check, killing every child left when the check exits): about 150 lines and a process-tree change on Linux, and macOS `none` still has no answer.
3. **Seatbelt claims behavioral diffs again (#476).** *Decided (as recommended):* (a) **yes, when the mark works**: once the executor ends every marked process after each check, and a start-up self-check shows the mark works on this macOS, `Backend::contains_processes` is true for Seatbelt, so it claims `behavioral-diff` and keeps base outcomes (the issue's acceptance). *Why:* the escape S-341 names is closed. The residual is a process a check asks launchd to start (an XPC service, `open`): it is not a descendant, so it carries no mark. That path was not tested; `launchctl submit` is refused inside the profile (measured), and such a process would escape the sandbox itself, which is RX.02's question rather than this one. *Not taken:* (b) kill marked processes but keep both gates closed on Seatbelt: no behavioral diffs on macOS until a later review.

## What was verified while writing this ticket

Reef at `30f532fd` (API revision 67, `reef-api/src/lib.rs:49`; schema 38, 38 files in `reef-daemon/src/db/migrations/`, the last `0046_evidence_link_base.sql`; ADR 0113 the latest; threat rows to S-384). Slots reserved for this ticket: **API revision 69**, **schema 40** with **`0048_*`**, **ADR 0115**, **S-391 to S-395**. It uses the revision, the ADR and S-391 to S-393. Other tickets in flight hold revisions 68 and 70, schemas 39 and 41, ADRs 0114 and 0116, S-386 to S-390 and S-396 to S-400. `API_DIGESTS` must have exactly `API_REVISION` entries (`reef-api/src/lib.rs:1297-1304`), so **pull request A takes the next free revision when it merges** (68 if it merges before the ticket holding 68) and appends one digest; the ADR and S-row numbers do not move. Paths are under `crates/` unless they start with `docs/` or `web/`. Each spike below was added to the workspace, run, and removed; the workspace holds only this brief and its README row.

### #459: reproduced on macOS

A spike in `reef-vcs/tests/vcs.rs`, beside `conflict_and_comment_commands_declare_agent_under_a_harness` and with its helpers (`fixture`, `conflicted`, `under_harness`, which sets `AI_AGENT=claude-code_2-1-316_agent`): a person takes the conflict (`conflict take <id> --actor human` under the harness), then `conflict release <id>` runs under the harness with no `--actor` and no `REEF_AGENT`.

```text
$ cargo test -p reef-vcs --test vcs -- spike_459 --nocapture
SPIKE taken state="taken" go_ahead=null
SPIKE release success=true out={ "error": null, ...
SPIKE last event reason="released" by_actor="human" state="queued" go_ahead="idn_40a1ec4d5125cb1e"
```

The agent's release succeeded, was recorded as a person's, granted the go-ahead (`tier::grant`, `assign/mod.rs:2199-2202`) and queued the conflict. Read in the code:

- `service/assignments.rs:400-406` passes `None` as `declared` to `caller_of` (`:47-85`), so the actor is `agent` only when the call carries an agent name.
- `assign::release` (`assign/mod.rs:2166-2221`) decides that the caller owns a `TAKEN` assignment by `person_identity_id` alone (`:2185-2190`): an agent on the same machine shares the default person identity, so a declared actor changes only whether `is_person` (`:2099-2101`) grants the go-ahead. Recording the actor alone (the issue's fix) leaves the release itself open (decision 1).
- `comments::update_inner` (`comments/mod.rs:1690-1694`) and `help::withdraw_inner` (`comments/help.rs:513-517`) compute the actor as `agent` when the call is remote or carries an agent name, else `human`; `create` (`comments/mod.rs:1344-1353`) already honours a declared actor. These two only change what is recorded: no rule reads the actor of a confirm, cancel or withdraw event (`comment_events.actor`, not in any API message).
- **Wrong in the issue:** "MCP with `agent`" has nothing to change: `ReleaseConflict`, `UpdateInstruction` and `WithdrawHelpRequest` are not MCP tools (`NOT_TOOLS`, `reef-vcs/src/mcp/tools.rs:850`, `:878`, `:882`). And #460 added no proto field (it used fields that existed), so its API bookkeeping is not the model; R3.26 PR 1 (`611d6f37`, `UndoOperationRequest.actor`) is.
- The web listener: `check_give_back` and `check_confirm` (`web/rules.rs:277`, `:214`) check only that no workspace is named. Once the requests carry an actor, a page could declare `AGENT`; the sibling rules refuse anything but a person's actor (`person`, `:155-158`), and these two must too.
- Who sends these requests: the CLI (`cli/conflict_assign.rs:751-771`; `cli/comment.rs:1060-1082` withdraw, `:1277-1302` every instruction move), the web UI (`web/src/views/conflict-actions.ts:111`, `ProposalComments.tsx:116`, both a person's and both leaving `actor` unset), and tests.

### #449: reproduced on Linux, as root

The bug needs bind-mounted stores, so root on Linux. A spike in `reef-daemon/tests/stores.rs` with its fixture (`fixture_with`, `build`, `create_ok`): for the copy backend and `auto`, create a workspace with store `deps` bind-mounted at `vendor/deps`, `stop_keeping`, rename the repository's root, `start`, `release_workspace(.., snapshot = false, ..)`. Run in a privileged container (`docker run --privileged` on `rust:1.96.0-bookworm`, the toolchain from `rust-toolchain.toml`, with `-e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=line-tables-only`):

```text
$ cargo test -p reef-daemon --features privileged-tests --test stores -- spike_449 --nocapture   # as root
SPIKE[copy] ws backend=Copy store mode=Bind privileged=true
SPIKE[copy] release ok=true
SPIKE[copy] dir exists=true ws root entries=["65f4f616695cce6b"]
SPIKE[copy] mounts under ws=["overlay /tmp/reef-eiRpPc/state/repos/49be…/ws/65f4f616695cce6b/vendor/deps overlay ro,nosuid,…"]
SPIKE[copy] reclaim detail=Some("repository directory gone; no final snapshot; tear-down skipped: mounts remain")
SPIKE[copy] store manifest=Ok("v1\n")
```

`auto` printed the same (inside the container `auto` picked the copy backend: its `/tmp` is itself an overlay). The kernel-overlay variant was not run locally; CI's root step runs it (below).

- **Out of date in the issue:** the store is no longer emptied. #447's review added a guard before the issue was filed: `tear_down_orphan` (`workspace/manager.rs:1042-1078`) checks `/proc/self/mounts` for a mount strictly under the root (`mount_under`, `:1084-1103`) and, if one is there, skips the tear-down and records `tear-down skipped: mounts remain`. What is left is the leak: the workspace directory and the read-only mount stay until a person removes them, and the reclaim says only that. The issue's second "Expected" (keep the directory and say so) is what `main` does; its first (unmount, then tear down) is this fix.
- The unmount exists: `detach_mounts_under` (`workspace/abandoned.rs:193-222`) detaches every mount under a path from the mount table, deepest first, with `MNT_DETACH | UMOUNT_NOFOLLOW`, and `fusermount_lazy` (`:225-235`) for FUSE. It includes the root itself and does not check the path between the root and each mount point for symlinks.
- A loaded workspace unmounts each store by name with a component walk that refuses a symlinked ancestor (`store::mount::unmount`, `checked_path`, `store/mount.rs:34-67`, `:245-305`). An orphan cannot: the store names come from the repository's `reef.toml` (`load_stores`, `workspace/stores.rs:237`), and the repository is gone.

### #476: reproduced on macOS; the fix measured

On `main`, Seatbelt (this machine; `REEF_EXECUTOR_TESTS_REQUIRE_SANDBOX=1`):

```text
$ REEF_EXECUTOR_TESTS_REQUIRE_SANDBOX=1 cargo test -p reef-executor --test executor -- \
    a_check_s_processes_end_with_it_only_in_a_containing_sandbox only_a_contained_sandbox_claims_behavioral_diffs
test only_a_contained_sandbox_claims_behavioral_diffs ... ok
test a_check_s_processes_end_with_it_only_in_a_containing_sandbox ... ok
```

The second test runs the issue's P3 probe as a `test` check through `exec.once` and asserts `alive() == !contains_processes()`: it passes because the `perl` process named by its marker is still alive after the job on Seatbelt. That is the escape. Not reproduced on Linux: bubblewrap contains it (the same test asserts that in CI's Linux leg), and `kind = "none"` is the same code as macOS's sweep by working directory.

**The fix: the sandbox is the mark.** A Seatbelt sandbox is inherited by every child, across `fork`, `exec` and `setsid`, and a sandboxed process can neither leave it nor apply another one. So a rule unique to one check's profile marks every process that check starts, and the executor can ask the kernel which processes carry it. Measured with a 20-line C program against `sandbox_check(pid, "mach-lookup", SANDBOX_FILTER_GLOBAL_NAME | SANDBOX_CHECK_NO_REPORT, name)` (libSystem; not in the public SDK header, used by WebKit and Chromium):

- A profile `(version 1)(allow default)(deny mach-lookup (global-name "dev.reef.job.a1b2c3"))` running the P3 probe (`fork`, `setsid`, `chdir /`): the escaped process answers `deny=1` for `dev.reef.job.a1b2c3` and `0` for an unrelated name `dev.reef.job.d4e5f6`.
- All 568 processes of this user scanned in 10 ms: exactly one matched (deny 1, other 0). 384 sandboxed processes with deny-by-default profiles answered 1 for both names, 20 others and every unsandboxed process 0 for both, and a process in another `allow default` profile 0 for both. So "denies the mark and allows the twin name" is the test; one name alone would match every deny-by-default sandbox.
- A path filter does not work: `sandbox_check` with `SANDBOX_FILTER_PATH` answers 1 for a path that does not exist, even for an unsandboxed process.
- A zombie answers 1 for both names, so a killed, unreaped process is not counted again.
- Inside the profile, `sandbox-exec` again fails (`sandbox_apply: Operation not permitted`), so a check cannot add a profile that would change its answers; and `launchctl submit` fails (exit 1) where it succeeds outside, so a check cannot hand a process to launchd that way.

The issue's other directions, read and not taken: a pool of throwaway uids needs root to create and switch users; `proc_listchildpids` polled from the check's pid races a double fork (the grandchild is reparented to launchd between polls); the audit session was not tried, since the mark answers the question with no privilege.

## Root causes

- **#459.** Three write requests have no field to declare the caller's actor, so the daemon guesses from the agent name, and `assign::release` decides ownership of a person's takeover by identity, not by who is calling.
- **#449.** The orphan path knows no store mounts (no entry, no repository to read `reef.toml` from), so it cannot unmount them and stops.
- **#476.** On Seatbelt the executor finds a check's processes by process group and working directory, both of which the process controls.

## Shipping: three pull requests

**Three pull requests, one per issue, opened and merged in the order A, B, C.** None depends on another, so a blocked one does not hold the next. Why three:

- They share no file. A is the conflicts and comments API (proto, daemon services, CLI, web rules); B is the workspace manager; C is the executor.
- They are tested on different legs: A on every leg, B only by CI's privileged Linux root step, C only by CI's macOS sandbox leg. One pull request would mix three reviews and three failure modes, and a revert of one would take the others.
- Only A changes the API, so only A races the other tickets for an API revision.
- A is S (about 120 lines of code, 200 of tests), B is S (about 60 and 80), C is M (about 250 and 250). Together they are M, above what one review holds well.

### Pull request A: #459, the actor on release, instruction moves and withdraw

**API (revision 69 by the slot; the next free at merge).** Append to each request, with this comment (the same as `AssignConflictRequest.actor`, `conflicts.proto:643-649`):

```proto
  // Who the caller is; unspecified for AGENT when the call carries an
  // agent name and HUMAN otherwise. Through the remote listener it is
  // always AGENT.
  TransitionActor actor = N;
```

`ReleaseConflictRequest.actor = 5` (`conflicts.proto:598-608`); `UpdateInstructionRequest.actor = 7` (`comments.proto:535-550`); `WithdrawHelpRequestRequest.actor = 5` (`comments.proto:590-599`). Bump `API_REVISION`, append one `API_DIGESTS` entry with the comment `// #459: ReleaseConflictRequest.actor, UpdateInstructionRequest.actor, WithdrawHelpRequestRequest.actor.`, and run `buf format -w` if `buf` is installed. Add to `ReleaseConflict`'s error list (`conflicts.proto:107-112`): "FAILED_PRECONDITION with reason RELEASE_NEEDS_PERSON when the caller's actor is an agent and a person took it". `web/src` regenerates its types at build; no web code changes.

**Reason.** `reef_api::error::RELEASE_NEEDS_PERSON` beside `TAKE_NEEDS_PERSON` (`reef-api/src/lib.rs:1104`): "`ReleaseConflict` of a person's takeover from an agent: only the person who took a conflict gives it back (#459)." `AssignError::ReleaseNeedsPerson` beside `TakeNeedsPerson` (`assign/mod.rs:346`), mapped like it (`ErrorKind` as `TakeNeedsPerson`, `:448`; reason, `:559`), with `Advice::hint("A person took this conflict over; only they give it back. A person whose shell runs a coding agent passes --actor human.")`.

**Daemon.**

1. `service/assignments.rs` `release` (`:366-430`): `let declared = crate::lifecycle::messages::actor_of(request.actor);` and pass `declared` to `caller_of` (`:400-406`) in place of `None`, as `assign` does (`:455-462`).
2. `assign::release` (`assign/mod.rs:2183-2197`): in the `Some(State::Taken)` arm, after the identity match, `if !is_person(caller) { return Err(AssignError::ReleaseNeedsPerson); }` (a match on identity first, so a release of someone else's takeover is still `ASSIGNMENT_HELD`). The grant at `:2199-2202` stays as is; with the refusal it is reached only by a person.
3. `comments/mod.rs`: add, beside `caller_parts`'s use,

   ```rust
   /// The actor a comment write records: always an agent through the remote
   /// listener, else what the call declared, else an agent when it carries
   /// an agent name and a person otherwise.
   fn resolved_actor(remote: bool, declared: Option<Actor>, agent: Option<&str>) -> Actor
   ```

   and call it from `create` (`:1344-1353`), `update_inner` (`:1690-1694`) and `help::withdraw_inner` (`help.rs:513-517`; a child module sees the parent's private function), replacing each inline expression. `UpdateRequest` and `WithdrawRequest` gain `pub actor: Option<Actor>` (doc: "The declared actor; `None` when the call declared none.").
4. `service/comments.rs` `update_instruction` (`:372-425`) and `withdraw_help_request` (`:485-533`): fill `actor: crate::lifecycle::messages::actor_of(request.actor)`.
5. `web/rules.rs`: `check_confirm` refuses `!request.workspace.is_empty() || !person(request.actor())`; `check_give_back` the same. Update both doc comments ("names no workspace and declares a person's actor"). `WithdrawHelpRequest` is not a web method; nothing to add.

**CLI.**

- `reef conflict release`: `ReleaseArgs` (`cli/conflict_assign.rs:89-98`) gains the same `--actor` field as `TakeArgs` (`:136-139`, same doc line); the request sets `actor: declared_actor(args.actor, ctx.agent.is_some()).into()`.
- `reef comment confirm|release|cancel|start|done|fail|withdraw`: `IdArgs`, `MessageArgs` and `FailArgs` (`cli/comment.rs:207-239`) gain that `--actor` field; `show`, which also uses `IdArgs`, gets its own `ShowArgs { id, scope }` so a read takes no `--actor`. `update` (`:1271-1302`) takes `actor: Option<ActorArg>` and sets `actor: declared_actor(actor, ctx.agent.is_some()).into()`; `withdraw` (`:1060-1082`) the same. Each dispatch arm (`:898-975`) passes `args.actor`.
- `reef schema`, `just doc` and the clap rules: the doc line has no `[default: …]` of clap's own (it is the existing text), so `just doc` passes as it does for `take`.

**Tests (A).**

1. **`vcs::release_and_instruction_moves_declare_agent_under_a_harness`** (`reef-vcs/tests/vcs.rs`, after the #458 test, same helpers): a person takes the conflict (`take <id> --actor human` under the harness); `release <id>` under the harness fails with reason `RELEASE_NEEDS_PERSON`, and `conflict assignment` still shows `state` `taken` and `go_ahead_identity_id` null; `release <id> --actor human` under the harness succeeds, its last event is `("released", "human")` and `go_ahead_identity_id` is set. Then an instruction written by a person (`comment add <rebased> --kind instruction -m x --actor human`) is confirmed under the harness with no flag; read the comment's events from the daemon (`daemon.handle.state().db.comment_events(repo_id, &id)`): the `confirm` event's `actor` is `agent`. Fails on `main` at the first refusal (the spike above: the release succeeds).
2. **`comments::withdraw_and_moves_record_the_declared_actor`** (`reef-daemon/tests/comments.rs`, which already writes help requests at `:1526`): with no `reef-agent` metadata, `WithdrawHelpRequest` with `actor: AGENT` records `actor` `agent`; `UpdateInstruction` (cancel) with `actor: AGENT` records `agent`; each with `actor` unset still records `human`. Fails on `main` (records `human`).
3. **`conflict_assignments::an_agent_cannot_give_back_a_persons_takeover`** (`reef-daemon/tests/conflict_assignments.rs`, beside `:558`'s release): a socket `AssignConflict { take }` as a person; `ReleaseConflict { actor: AGENT }` is `RELEASE_NEEDS_PERSON` and leaves the row `taken` with no go-ahead; `ReleaseConflict {}` (unspecified, no agent name) releases with a go-ahead, as today; a `write` token through the remote listener still gets `ASSIGNMENT_HELD` or `PERMISSION_DENIED` as today (do not change those).
4. **`web::rules::tests::web_give_backs_name_no_workspace`** and the confirm test (`web/rules.rs:426`, `:531`): add a request with `actor: AGENT`, refused through the web listener and allowed off it.
5. The digest test in `reef-api` passes with the new entry.

Mutations, each must fail a committed test: drop the `declared` argument (test 1, 3); drop the `is_person` refusal (tests 1, 3); drop `person(...)` from `check_give_back` (test 4).

**Docs (A).** ADR 0096 decision 2: append "*Amended 2026-12 (#459):* `reef conflict release`, the `reef comment` instruction moves and `withdraw` declare the same way; an agent's release of a person's takeover is refused (`RELEASE_NEEDS_PERSON`)." `docs/conflicts.md:138`: after "`reef conflict release <id>` gives it back to the queue", add "; only the person who took it, so a caller that names or declares an agent is refused (`RELEASE_NEEDS_PERSON`), and `--actor human` overrides". `docs/comments.md`: in the section on confirming, one sentence that the moves declare `agent` under a harness as `reef comment add` does. CHANGELOG, Unreleased, Upgrading: "The daemon serves API revision N (#459): `ReleaseConflictRequest.actor`, `UpdateInstructionRequest.actor`, `WithdrawHelpRequestRequest.actor`. Under a coding agent with no `REEF_AGENT`, `reef conflict release`, the `reef comment` instruction moves and `withdraw` now record `agent`; an agent's release of a person's takeover is refused (`RELEASE_NEEDS_PERSON`); `--actor human` overrides. No migration." Under Security: "An agent can no longer give back a person's conflict takeover and record a person's go-ahead (#459)."

### Pull request B: #449, unmount an orphan's mounts, then tear down

**Change.**

1. Move `detach_mounts_under` and `fusermount_lazy` from `workspace/abandoned.rs:193-235` to `backend/fs_util.rs` (both `#[cfg(target_os = "linux")]`, `pub(crate)`), with one change of signature and one of behaviour:

   ```rust
   /// Detaches every mount under `root` (`root` itself too when `with_root`),
   /// deepest first, as the mount table names them, with MNT_DETACH and
   /// UMOUNT_NOFOLLOW (FUSE through `fusermount3 -uz` when unprivileged).
   /// A mount point with a component between `root` and it that is not a
   /// directory (a symlink an agent swapped in) is left mounted and named in
   /// the error, as `store::mount::unmount` leaves it. Gone is fine.
   pub(crate) fn detach_mounts_under(root: &Path, with_root: bool) -> io::Result<()>
   ```

   The component check is `store::mount::checked_path`'s: for each component from the canonical root down to the mount point's parent, `symlink_metadata` must say directory. `remove_abandoned` calls it with `with_root = true` (its behaviour unchanged except the new check). Keep `abandoned.rs`'s test `remove_abandoned_does_not_follow_symlinks` passing.
2. `tear_down_orphan` (`workspace/manager.rs:1042-1052`), Linux: canonicalize `record.path` once (on error, keep today's path). Call `detach_mounts_under(&root, false)` on `spawn_blocking`; on `Err`, log a warning and push `format!("unmount failed: {error}")` to `details`. Then run the existing `mount_under(&root)` check: if a mount remains, keep today's skip and `TEAR_DOWN_SKIPPED_MOUNTS`; else tear down as today. `with_root = false` because an overlay root is the backend's to unmount (`unmount_root` in its `tear_down`).
3. Doc comment of `tear_down_orphan` (`:1013-1041`): replace the last paragraph with: "On Linux it first detaches every mount strictly under the root, from the mount table, and tears down only if none remains; a mount it cannot detach, or one under a symlinked path, keeps the directory and is recorded as `tear-down skipped: mounts remain` (#449)."

**Tests (B).** All Linux root, in `reef-daemon/tests/stores.rs`, which CI's "Kernel overlayfs and store bind mounts (root)" step runs (`binary(stores)`, `.github/workflows/ci.yml:448`). Each starts `if !daemon.handle.state().manager.stores().privileged() { eprintln!("skipped: needs CAP_SYS_ADMIN (run as root)"); return; }`, as `bind_mount_is_read_only` does, and is `#[cfg(all(target_os = "linux", feature = "privileged-tests"))]`.

1. **`an_orphan_s_store_mounts_are_detached_on_release`**: the spike's scene with the copy backend (`config.file.workspace.backend = BackendChoice::Named(BackendKind::Copy)`). After the release: the workspace path does not exist; no line of `/proc/self/mounts` names a path under it; the newest reclaim for the workspace (`db.reclaims(None, 10)`) has a `detail` that does not contain `mounts remain`; `store_dir(&daemon).join("manifest")` still reads `LOCKFILE` and `assert_sealed` holds. Fails on `main` (the directory exists and the mount remains, the spike's output).
2. **`an_orphan_overlay_workspace_s_store_mounts_are_detached`**: the same with `auto`; skip with a message when the workspace's backend is not `Overlayfs` (a container whose state directory is on an overlay picks copy). CI's root step runs kernel overlay.
3. **`fs_util::tests::a_mount_under_a_symlinked_path_is_kept`** (unit, `backend/fs_util.rs`, `#[cfg(all(target_os = "linux", feature = "privileged-tests"))]`, returns early unless root): bind-mount a temporary directory at `root/real/m`; make `root/link` a symlink to `root/real`; `detach_one(&root, &root.join("link/m"), "none")` returns an error naming `root/link` and `/proc/self/mounts` still lists `root/real/m`; then `detach_one(&root, &root.join("real/m"), "none")` succeeds and the mount is gone. Clean up with `umount2(MNT_DETACH)`.

For test 3, split the loop body of `detach_mounts_under` into `fn detach_one(root: &Path, point: &Path, fstype: &str) -> io::Result<()>` (the component check, then the unmount), private to `fs_util`.

Mutations: skip the detach (test 1); drop the component check (test 3).

**Docs (B).** No user document describes an orphan's release beyond the reclaim detail, so the doc comment above and the CHANGELOG carry it. CHANGELOG, Fixed: "Releasing a workspace whose repository directory is gone now detaches its store mounts and removes its directory, instead of leaving both (#449)."

### Pull request C: #476, end every process a Seatbelt check starts

**Data shape.** One new type, in `sandbox.rs`:

```rust
/// A global name a check's Seatbelt profile refuses to look up. Every
/// process in that sandbox carries the refusal: a sandbox is inherited
/// across fork, exec and setsid, and macOS refuses to apply a second one
/// inside it. A process is marked when the kernel says it may not look up
/// the name but may look up the twin, `<name>.unmarked`; any other profile
/// answers both alike (ADR 0115).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark(String);

impl Mark {
    /// A mark for one check: `dev.reef.check.<executor pid>.<n>`, `n` from a
    /// process-wide `AtomicU64`.
    pub fn for_check() -> Mark;
    /// A mark for every check of the executor whose work directory is
    /// `work`: `dev.reef.work.<the first 16 hex digits of SHA-1 of its real
    /// path>` (`sha1dc`, as `githash.rs` uses it).
    pub fn for_work_dir(work: &Path) -> Mark;
    pub fn name(&self) -> &str;
    fn twin(&self) -> String; // format!("{}.unmarked", self.0)
}
```

`Policy` gains `pub marks: Vec<Mark>` (doc: "Names that mark every process in the sandbox (Seatbelt only)."). Every `Policy { … }` that lists its fields gets `marks: Vec::new()` (`probe.rs:418`, `sandbox.rs:483`, `:542`, `:574`, `tests/executor.rs:1001`).

**Profile.** `seatbelt_profile` (`sandbox.rs:327-414`) appends, after the process rules at `:410-412`, one line per mark: `(deny mach-lookup (global-name "<name>"))`, through `sbpl_string`. Nothing else in the profile changes. bubblewrap and `none` ignore `marks`.

**Finding and ending marked processes** (`run.rs`, beside `sweep`):

```rust
/// Whether `pid` carries `mark` (macOS; false elsewhere).
pub fn marked(pid: u32, mark: &Mark) -> bool;

/// Kills every process that carries `mark`, until a listing finds none:
/// at most 50 listings, 10 ms apart. Returns how many still carried it
/// after the last (0 on success; always 0 off macOS).
pub fn sweep_marked(mark: &Mark) -> usize;
```

`marked` on macOS declares, in an `unsafe extern "C"` block with a `// SAFETY` comment like `cwd_of`'s, `fn sandbox_check(pid: libc::pid_t, operation: *const c_char, filter: c_int, ...) -> c_int;` and `static SANDBOX_CHECK_NO_REPORT: c_int;`, with `const SANDBOX_FILTER_GLOBAL_NAME: c_int = 2;`. It returns true exactly when `sandbox_check(pid, "mach-lookup", SANDBOX_FILTER_GLOBAL_NAME | SANDBOX_CHECK_NO_REPORT, name) == 1` and the same call with the twin returns `0`. `sweep_marked` lists with the existing `processes()` (`run.rs:393`), skips its own pid and pids at most 1, and `SIGKILL`s each marked pid.

**Where it runs.**

1. `run::Spec` gains `pub mark: Option<Mark>`; `run::run` after `sweep(&spec.sweep)` (`:172`) calls `sweep_marked` when set, and `Ran` gains `pub survivors: usize` (doc: "Processes carrying the check's mark that the executor could not end."; 0 in `not_started` and in `job.rs`'s error arm).
2. `job.rs` (`:711-755`): for a Seatbelt backend, `let mark = Mark::for_check();`, `policy.marks = vec![mark.clone(), Mark::for_work_dir(&ctx.config.work_dir)]`, `Spec { mark: Some(mark), … }`; for the others `marks` empty and `mark: None`. After the run, if `ran.survivors > 0`: `tracing::error!(check = %check.name, survivors = ran.survivors, "processes of a check survived the executor's sweep; stopping")` and `let _ = ctx.stop.send(true);` (the executor shuts down rather than run another base with them alive).
3. `serve::take_work_dir` (`serve.rs:78-106`), after the lock and before the job directories are removed: `crate::run::sweep_marked(&Mark::for_work_dir(work))`, logging a warning when it returns more than 0. This ends what a crashed or killed executor's checks left, as bubblewrap's `--die-with-parent` does.
4. `Backend::contains_processes` (`sandbox.rs:141-149`): `Backend::Bubblewrap { .. } => true`, `Backend::Seatbelt { program } => crate::sandbox::marks_work(program)`, `Backend::None => false`. Update its doc comment.
5. `marks_work(program: &Path) -> bool`, cached in a `static OnceLock<bool>`: on macOS, run `program -p <profile with one Mark::for_check()> -- /bin/sleep 10`, poll `marked(child pid)` every 10 ms for up to 2 s, then check `!marked(std::process::id())`, kill and wait the child; true only if both held. Off macOS, false. A macOS that answers otherwise (the call is private API) leaves Seatbelt fail-closed as today.
6. `reef executor check` and `reef executor run` already print `not claimed` from `serve::kinds`; with marks working, Seatbelt lists `behavioral-diff` as claimed. No CLI code changes.

`behavior::not_claimed` and `OutcomeCache::new` read `contains_processes` and change by it alone; update their doc comments (`behavior.rs:254-262`, `:272-276`) to say Seatbelt contains processes by its mark. The tests' hatch (`claim_uncontained_behavioral_diffs`) stays for `none`.

**Tests (C).** macOS tests are `#[cfg(target_os = "macos")]` and skip with a message unless `Backend::Seatbelt` self-tests (`sandbox()` in `tests/executor.rs:133` already fails under `REEF_EXECUTOR_TESTS_REQUIRE_SANDBOX=1`, as CI's macOS leg sets).

1. **`executor::a_check_s_processes_end_with_it_in_a_containing_sandbox`** (rename of `a_check_s_processes_end_with_it_only_in_a_containing_sandbox`, `tests/executor.rs:2191`): `if exec.ctx.backend == Backend::None { eprintln!("skipped: kind none contains nothing"); return; }`, then `assert!(!alive(), "sandbox {}", kind)` after the 3 s wait. Fails on `main` on macOS (the probe survives, the run above).
2. **`executor::a_leftover_process_never_poisons_a_kept_base`** (`:2087`): build the executor with `executor_as(&daemon, client.clone(), own, false, false)` (no hatch); skip when `!exec.ctx.backend.contains_processes()`. Add: the second job's object's annotations have `base.cached == true` (the base run of job 1's pair `y` was kept). Keep the `(newly_failing, unchanged) == (1, 0)` assertion. Fails on `main` on macOS: with no hatch the job is not claimed and `exec.once(..).unwrap()` panics.
3. **`executor::a_crashed_executor_s_check_processes_end_at_the_next_start`** (macOS): with a temporary work directory, spawn through `Backend::command` a policy whose `marks` is `[Mark::for_work_dir(work)]` running `perl -MPOSIX -e 'fork and exit; setsid(); chdir q(/); $0 = q(<marker>); sleep 60'`; wait until `pgrep -f <marker>` finds it; call `serve::take_work_dir(work)`; within 2 s `pgrep` finds nothing. Use the file's `Reaper` for cleanup.
4. **`run::tests::a_marked_process_is_found_wherever_it_goes`** (unit, macOS): the same perl probe under a profile with `Mark::for_check()`; `marked(probe pid, &mark)` is true, `marked(std::process::id(), &mark)` is false, `marked(probe pid, &Mark::for_check())` (another mark) is false; `sweep_marked(&mark) == 0` and the probe is gone.
5. **`sandbox::tests::marks_are_refused_global_names`** (unit, every OS): `seatbelt_profile` of a policy with one mark contains `(deny mach-lookup (global-name "dev.reef.check.`; with `marks` empty the profile equals today's (compare with the existing `profiles_deny_the_network_writes_and_hidden_reads` fixture).
6. **`behavior::only_a_sandbox_that_contains_processes_claims_behavioral_diffs`** (`behavior.rs:1140`) and **`executor::only_a_contained_sandbox_claims_behavioral_diffs`** (`:2154`): assert claims equal `backend.contains_processes()` for Seatbelt instead of "never"; `none` still never claims.

Test 4 also starts `/bin/sleep 10` under `sandbox-exec -p '(version 1)(deny default)(allow process-exec)(allow process-fork)(allow file-read*)'` and asserts it is not marked: a deny-by-default sandbox refuses both names, which only the twin tells apart.

Mutations: drop the twin check in `marked` (test 4's deny-by-default process); drop the `sweep_marked` call after a check (tests 1, 2); drop the start-up sweep (test 3).

**Linux and macOS coverage (C).** The mark is macOS-only code behind `cfg(target_os = "macos")`, with stubs elsewhere (`marked` false, `sweep_marked` 0, `marks_work` false). CI's "executor sandbox (macos-15, hosted)" leg runs `cargo nextest run -p reef-executor` and the CLI's executor tests with `REEF_EXECUTOR_TESTS_REQUIRE_SANDBOX=1` (`ci.yml:308-330`): it runs tests 1 to 6 with Seatbelt. The Linux leg builds the stubs and runs tests 1, 2 and 6 under bubblewrap, unchanged in outcome. Build and clippy the Linux side locally in the privileged container (below) before pushing; macOS never compiles it.

**Docs (C).** ADR 0115 and the rows below; `docs/executor.md:236` ("Which executors claim them"): replace the Seatbelt sentences with "On Seatbelt each check's profile also refuses to look up a name unique to that check, which every process the check starts inherits and cannot shed; after each check the executor kills every process carrying it, and at start every process carrying its work directory's name (a crashed run's). An executor that cannot end them stops. Seatbelt executors claim `behavioral-diff` when a start-up self-check shows the mark works. With `kind = "none"` a process that starts its own session and leaves the job's directory still escapes, so those executors fail closed." `:295` (macOS limits): replace the bullet with the launchd residual (below). CHANGELOG, Security: "On macOS, a process a check starts no longer outlives the check by leaving its session and the job's directory; Seatbelt executors claim `behavioral-diff` and keep base outcomes again (#476)."

## ADR 0115

`docs/adr/0115-seatbelt-process-mark.md`, "A check's Seatbelt sandbox marks its processes", and the README index row. Amends 0060 (decision 5: the sandbox also identifies the check's processes) and 0105 (Seatbelt claims behavioral diffs). Context: #476 and the measurements above. Decision: the mark, the twin test, the per-check and per-work-directory names, the sweep's bound and the executor's stop, the self-check that fails closed; `none` unchanged (decision 2). Consequences: Seatbelt contains a check's descendants; a process started through launchd (an XPC service, LaunchServices) is not a descendant and is not marked; `sandbox_check` is private API, so a macOS release that changes it turns Seatbelt fail-closed rather than open. Alternatives: a uid per check (root), `proc_listchildpids` polling (races a double fork), the audit session (not needed), a subreaper for `none` (decision 2, not taken). Add `"Amended by [0115](0115-seatbelt-process-mark.md)."` to 0060 and 0105.

## Threat model rows

New rows, after S-384 in number order with the other tickets' rows:

| ID | Threat | Actor | Severity | Description | Mitigation |
| --- | --- | --- | --- | --- | --- |
| S-391 | An agent gives back a person's takeover as a person | A coding agent with no `REEF_AGENT` | Medium | `ReleaseConflict`, `UpdateInstruction` and `WithdrawHelpRequest` carried no actor, so the daemon recorded a harness agent as a person; an agent's release of a conflict a person took was recorded as the person's go-ahead and queued it for the agent to claim (#459). | Fixed in #459: the three requests carry `actor`; the CLI declares `agent` under a harness; a release of a `TAKEN` assignment by a caller whose actor is not a person's is refused (`RELEASE_NEEDS_PERSON`), and the web listener refuses a declared agent on `ReleaseConflict` and `UpdateInstruction`. Tests: `vcs::release_and_instruction_moves_declare_agent_under_a_harness`, `conflict_assignments::an_agent_cannot_give_back_a_persons_takeover`, `comments::withdraw_and_moves_record_the_declared_actor` |
| S-392 | An orphaned workspace's store mounts outlive it | Environment (a repository directory deleted with a workspace open) | Low | A workspace with no loaded entry kept its read-only store bind mounts and its directory on release, recorded as `tear-down skipped: mounts remain` (#449; #447 had stopped its tear-down from emptying the store through the mount). | Fixed in #449: the release detaches every mount strictly under the root from the mount table, skipping one under a symlinked path, and tears down only when none remains. Tests: `stores::an_orphan_s_store_mounts_are_detached_on_release`, `stores::an_orphan_overlay_workspace_s_store_mounts_are_detached`, `fs_util::tests::a_mount_under_a_symlinked_path_is_kept` |
| S-393 | A Seatbelt check's process outlives the check | A tree's code | Medium | A process a check starts that calls `setsid` and leaves the job's directory escaped the group kill and the working-directory sweep on Seatbelt, so it could hold a port or a lock while later checks, other jobs' among them, ran (#476). | Fixed in #476 for Seatbelt: each check's profile refuses a name unique to it, which every descendant inherits; the executor kills every process carrying it after the check and every process carrying its work directory's name at start, and stops if any survives 50 rounds. Not covered: a process launched through launchd (XPC, LaunchServices), which is not a descendant; `launchctl submit` is refused inside the profile (measured). `kind = "none"` is unchanged. Tests: `executor::a_check_s_processes_end_with_it_in_a_containing_sandbox`, `executor::a_crashed_executor_s_check_processes_end_at_the_next_start`, `run::tests::a_marked_process_is_found_wherever_it_goes` |

Rows to change (keep each row's other text):

- **S-341**: replace "on Seatbelt and `kind = \"none\"` one that calls `setsid` and leaves the job's directory escapes the group kill and the sweep" with "with `kind = \"none\"` one that calls `setsid` and leaves the job's directory escapes the group kill and the sweep (on Seatbelt since #476 it does not, S-393)"; replace "only an executor whose sandbox ends every process a check starts (bubblewrap: …) claims" with "only an executor whose sandbox ends every process a check starts (bubblewrap: …; Seatbelt: the check's mark, S-393) claims"; "Seatbelt and `none` executors claim no such job" becomes "`none` executors claim no such job". Add the tests `executor::a_check_s_processes_end_with_it_in_a_containing_sandbox`, and rename the old one.
- **S-156**: after "an agent can declare itself human", add "; the same holds for `ReleaseConflict` since #459 (S-391)".
- **S-299**: add the test `vcs::release_and_instruction_moves_declare_agent_under_a_harness`.

S-394 and S-395 are unused.

## Order of work

1. **Pull request A.** Test 1 first, on `main`: it fails at the refusal. Then the proto fields, revision and digest; the reason; the daemon (steps 1 to 5); the CLI; tests 2 to 5; the docs. `just doc`, `just preflight`, the `reef-vcs` and `reef-daemon` suites, `just web-check` (the generated types change).
2. **Pull request B.** In the privileged Linux container: test 1 first, failing on `main`; move and change `detach_mounts_under`; `tear_down_orphan`; tests 2 and 3; `cargo nextest run -p reef-daemon --features privileged-tests -E 'binary(stores) | test(/abandoned/)'` as root; docs.
3. **Pull request C.** On macOS outside any sandbox: test 1 first, failing on `main`; `Mark`, the profile line, test 5; `marked` and `sweep_marked`, test 4; `Spec.mark`, `Ran.survivors`, `job.rs`; the start-up sweep, test 3; `marks_work` and `contains_processes`, tests 2 and 6; then the Linux build and clippy in the container; ADR 0115, rows, docs.

## Verification

```sh
# A (any OS)
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only cargo test -p reef-vcs --test vcs -- declare_agent_under_a_harness
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only cargo test -p reef-daemon --test conflict_assignments --test comments
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only cargo test -p reef-daemon --lib web::rules
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only cargo test -p reef-api
just web-check && just doc && just preflight

# B (Linux, root): the privileged container, from the workspace
docker run --rm -it --privileged -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=line-tables-only \
  -e CARGO_TARGET_DIR=/target -v reef-target:/target -v "$PWD":/src -w /src rust:1.96.0-bookworm \
  cargo test -p reef-daemon --features privileged-tests --test stores -- orphan --nocapture

# C (macOS, from a plain terminal, not inside a sandboxed tool)
REEF_EXECUTOR_TESTS_REQUIRE_SANDBOX=1 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only cargo test -p reef-executor
# the issue's probe by hand: a scratch daemon (its own REEF_STATE_DIR and REEF_SOCKET in a mktemp -d,
# REEF_CONFIG an empty file), a scratch repository whose reef-checks.toml has a `test` check running
#   perl -MPOSIX -e 'fork and exit; setsid(); chdir q(/); open STDIN, q(</dev/null); open STDOUT, q(>/dev/null); open STDERR, q(>/dev/null); $0 = q(marker); sleep 120'
# `reef executor run --once`, then `pgrep -fl marker` prints nothing; `reef executor check` lists behavioral-diff as claimed.
```

## Out of scope

- `kind = "none"` containment (decision 2).
- Processes started through launchd by a check (XPC services, `open`); a profile rule against them is a sandbox question for a later review.
- Recording the actor of other comment or conflict events, and exposing `comment_events.actor` in the API.
- Unmounting an orphan's overlay root differently from the backend's own `unmount_root`.

## Follow-ups to file

- None for `none`: decision 2 settled it. File a Linux subreaper for `none` only if a user asks.
- The launchd residual of S-393, if RX.02 rates it above Low.

## Risks

- **`sandbox_check` is private API.** A macOS release could change its answers. `marks_work` checks it at start and leaves Seatbelt fail-closed, so the cost is behavioral diffs off on that macOS, not an open gate.
- **The sweep kills by mark only.** A mark name is unique per executor pid and check, so a concurrent check of the same executor keeps its processes; a check that forks faster than 50 rounds can kill stops the executor, which is loud and safe.
- **API revision races.** Pull request A takes the next free revision when it merges; rebase and renumber the digest entry if another ticket merges first.
- **The web listener's new refusals.** The web UI never sets `actor` on these calls, so it is unaffected; a page that did would now be refused.

## Acceptance criteria

- A: an agent under a harness cannot give back a person's takeover; the instruction moves and withdraw record `agent` under a harness; the three requests carry `actor` at the next API revision.
- B: an orphaned workspace with bind-mounted stores is released with no directory and no mount left, and its store intact.
- C: the P3 probe leaves no process behind on Seatbelt, a crashed executor's checks' processes end at its next start, and Seatbelt claims `behavioral-diff` and keeps base outcomes only when the mark works.
- ADR 0115, the new and changed threat rows, the docs and the CHANGELOG lines are in their pull requests; each pull request passes `just doc` and `just preflight`, and its suites.

## Implementer checklist

Read `AGENTS.md`, `CONTRIBUTING.md` and the `justfile` first; where they and this list differ, they win.

- [ ] Run `just free-disk --delete` at the start of each pull request, and build with `CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only` (and `-e` for both on `docker run`).
- [ ] One Reef workspace per pull request: `reef ws create --new-on main --purpose "#459 release actor"` (and `#449 orphan store mounts`, `#476 seatbelt mark`); work in the path it prints.
- [ ] Before A's bump: read `API_REVISION` and the last `API_DIGESTS` entry on `main`; take the next free revision and append exactly one digest.
- [ ] Write each pull request's first test before its fix and see it fail on `main`.
- [ ] C runs on macOS from a plain terminal: `sandbox-exec` refuses to nest inside a sandboxed tool, and the tests then run unsandboxed (they fail under `REEF_EXECUTOR_TESTS_REQUIRE_SANDBOX=1`, as they should).
- [ ] Describe each change with a `Signed-off-by:` trailer; publish with `reef publish`; open each pull request with `.github/PULL_REQUEST_TEMPLATE.md`'s sections, linking this brief.
- [ ] Run the thermo-nuclear review round on each pushed head (AGENTS.md, Review) and answer its findings.
- [ ] Do not touch: the evidence format, `AssignConflictRequest`, `claim`'s rules, the bubblewrap arguments, `run::sweep`'s working-directory rule, `remove_abandoned`'s behaviour beyond the symlink check.
- [ ] Never point a scratch daemon or command at the real repository; kill only processes you started and stop any container you start.
