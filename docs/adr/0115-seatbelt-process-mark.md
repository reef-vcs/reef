# 0115. A check's Seatbelt sandbox marks its processes

- Status: accepted
- Date: 2026-12-10
- Ticket: #476

## Context

[0060](0060-reference-executor.md) decision 5 has every check run in a sandbox, and [0105](0105-behavioral-diff-evidence.md) lets only an executor whose sandbox ends every process a check starts claim a `behavioral-diff` job and keep a base outcome: a process the tree's code leaves behind can hold a port or a lock a later base run needs, so a real break in another change reads as unchanged (S-341). bubblewrap answers it: the check is PID 1 of its own PID namespace, which the kernel empties when it exits.

Seatbelt had no answer. The executor found a check's processes by its process group and by its working directory (`reef_executor::run::sweep`), and a process controls both: a check that calls `setsid()` and `chdir("/")` leaves the group and the directory behind and outlives the job (#476, S-393). So Seatbelt executors claimed no `behavioral-diff` job, and kept no base outcome.

Measured while writing the ticket, on macOS:

- A sandbox is inherited across `fork`, `exec` and `setsid`, and macOS refuses to apply a second one inside it (`sandbox_apply: Operation not permitted`). So a rule in one check's profile marks every process that check starts, and a process cannot shed the mark.
- `sandbox_check(pid, "mach-lookup", SANDBOX_FILTER_GLOBAL_NAME | SANDBOX_CHECK_NO_REPORT, name)` (libSystem; not in the public SDK header, used by WebKit and Chromium) answers whether a process may look a global name up. A profile `(version 1)(allow default)(deny mach-lookup (global-name "dev.reef.job.a1b2c3"))` running the probe (`fork`, `setsid`, `chdir /`) makes the escaped process deny that name and allow an unrelated one; the 568 processes of one user scan in 10 ms and exactly one matched.
- One name alone is not enough: every deny-by-default sandbox refuses every name. The twin, `<name>.unmarked`, tells them apart. 384 sandboxed processes with deny-by-default profiles answered 1 for both names; 20 unsandboxed processes and a process in another `allow default` profile answered 0 for both.
- A path filter does not work: `sandbox_check` with `SANDBOX_FILTER_PATH` answers 1 for a path that does not exist, even for an unsandboxed process. A zombie answers 1 for both names, so a killed, unreaped process is not counted again.
- Inside the profile, `sandbox-exec` again fails, so a check cannot add a profile that would change its answers, and `launchctl submit` fails where it succeeds outside.

## Decision

**The mark.** `reef_executor::sandbox::Mark` is a global name a check's Seatbelt profile refuses: `(deny mach-lookup (global-name "<name>"))`, one line per mark, after the process rules. Every process in the sandbox carries the refusal.

**The twin test.** `reef_executor::run::marked(pid, mark)` is true when the kernel says `pid` may not look up the mark but may look up its twin, `<name>.unmarked`. Any other profile answers both alike.

**Two names.** `Mark::for_check()` is `dev.reef.check.<executor pid>.<n>`, so a concurrent check of the same executor keeps its own processes; `Mark::for_work_dir(work)` is `dev.reef.work.<the first 16 hex digits of SHA-1 of the work directory's real path>`, and every check of the executor carries it, so a crashed or killed executor's processes are still named.

**Ending them.** After each check the executor kills every process carrying the check's mark, until a listing finds none: at most 50 listings 10 ms apart. If any survives, the executor stops rather than run another base with it alive. At start, before it removes the job directories a crashed run left, it sweeps the work directory's mark, as bubblewrap's `--die-with-parent` does on Linux.

**Claiming diffs.** `Backend::contains_processes` is true for Seatbelt when a start-up self-check shows the mark works: `sandbox-exec` with a profile carrying one mark runs `/bin/sleep 10`, the child answers as marked, and the executor does not. A macOS that answers otherwise, since `sandbox_check` is private API, leaves Seatbelt fail-closed as before: no `behavioral-diff` job claimed, no base outcome kept.

**`none` unchanged.** `kind = "none"` still contains nothing and still claims no `behavioral-diff` job. It is chosen where no sandbox applies (a container, a VM, a sandboxed harness), and needs an answer of its own that macOS does not have.

## Consequences

- Seatbelt contains a check's descendants: S-393's escape is closed, and S-341's rule holds on macOS again.
- A process a check asks launchd to start (an XPC service, `open`) is not a descendant and carries no mark, so it can outlive the job. `launchctl submit` is refused inside the profile (measured), and such a process would escape the sandbox itself, which RX.02 reviews rather than this ticket.
- `sandbox_check` is private API. A macOS release that changes it turns Seatbelt fail-closed, not open: the cost is behavioral diffs off on that macOS.
- The sweep kills by mark only. A check that forks faster than 50 rounds can be killed stops the executor, which is loud and safe.
- The profile gains one line per mark: two for a check.

## Alternatives

- **A uid per check.** Needs root to create and switch users.
- **`proc_listchildpids` polled from the check's pid.** Races a double fork: the grandchild is reparented to launchd between polls.
- **The audit session.** Was not needed: the mark answers the question with no privilege.
- **A per-check reaper for `kind = "none"`.** `prctl(PR_SET_CHILD_SUBREAPER)` in a helper process between the executor and the check: about 150 lines and a process-tree change on Linux, and macOS `none` still has no answer. Not taken.
- **Kill marked processes but keep both gates closed on Seatbelt.** No behavioral diffs on macOS until a later review; not taken, since the escape S-341 names is closed and the residual is launchd's.
