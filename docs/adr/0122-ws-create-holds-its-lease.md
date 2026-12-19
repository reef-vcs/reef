# 0122. `ws create` holds its lease while the program that ran it runs

- Status: accepted
- Date: 2026-12-18
- Ticket: #386 (its first item)
- Amends: [0053](0053-workspace-provider-contract.md) (its first rejected alternative)

## Context

`reef ws run`, `reef mcp` and `reef ws provider --hold-while` each keep a workspace's lease alive while their process runs. `reef ws create` did not: it printed the path and exited, and nothing renewed the lease. An agent that ran it and then worked for longer than the lease and its grace (35 minutes by default) lost the directory mid-build, three times in one day of dogfooding, and agents took to looping `reef ws renew`. Agents do not read the guide reliably, so a fix that needs them to do something new is no fix. An abandoned workspace must still be reclaimed.

ADR 0053 rejected provider flags on `ws create`, because its help is what agents read and they would pay for plumbing they never pass.

## Decision

1. **`ws create` starts 0053's follower by default.** Before the create it resolves `parent`, the nearest ancestor of `reef` that is not a shell and whose start time it can read (macOS hides another user's, such as the root-owned `login` a terminal runs its shell under, so the walk passes over it); an agent's harness runs commands through a shell, so that is the agent's own process. After the create it spawns `reef ws renew --follow --while-pid <holder>`. Nothing is asked of the agent, and on success nothing new is printed.
2. **One flag, for the cases the default gets wrong:** `--hold-while <PID|parent|none>`. A named holder that is not running fails before anything is created (`HOLDER_NOT_RUNNING`). With no flag, a missing holder or a follower that cannot start leaves the workspace created, unheld, with a stderr note naming `reef ws renew <id>`. Against a remote daemon there is no follower, since `ws renew --follow` is local only.
3. **The holder record says who releases the workspace:** `released_by`, `program` for a provider's follower (and for a record written before this field) or `creator` for `ws create`'s. Only a `program` record makes `reef here` report `held: true`, or keeps a workspace on a provider's release for another holder. A creator still releases its own workspace.
4. **A creator's follower stops renewing after 24 hours**, the default `lease.max`. `parent` can be a long-lived process (a terminal app, a tmux server, an open agent session), and the ceiling bounds how long it keeps a workspace it forgot. A provider's follower has no ceiling: its program releases through a hook.

## Alternatives considered

- **Keep 0053's rejection, and tell agents to pass a flag or loop `ws renew`.** That is the behavior that failed. The flag here is the exception, not the way in: the default needs no flag, and the help stays within its budget (0051).
- **The daemon watching a pid.** Still a daemon and API change for what a client can do (0053), and it cannot see a pid on another machine.
- **A longer default lease.** Moves the cliff for long sessions and keeps every abandoned workspace longer, `ws run`'s and the MCP server's included.
- **Renewing on activity** (snapshots, RPCs). A long build or a review wait writes nothing, so a working agent loses its workspace.
- **Holding the interactive shell when stdin is a terminal.** A harness that runs commands on a pty would hold a per-command shell and get the old behavior back.
