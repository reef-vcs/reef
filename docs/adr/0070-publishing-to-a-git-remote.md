# 0070. Publishing to a git remote

- Status: accepted
- Date: 2026-11-09
- Ticket: [#258](https://github.com/reef-vcs/reef/issues/258) ([brief](../dev-tickets/phase-3/issue-258-reef-publish.md))

## Context

A team whose work reaches `main` as pull requests needs each agent's change on a branch of the git remote, and Reef had no way to put it there: agents left Reef for `git push` from the root checkout (#194, question 2). The landing service will push landed history (R3.17), and gitoxide will replace the git subprocess (R4.14), but neither is a review branch, and both are later.

jj-lib pushes through `push_refs`, which spawns the configured git, leases each ref on its expected position, and writes jj's private fetched-ref namespace inside the call. Reef's daemon runs every repository write on one thread per repository under a create lock, and holds no credentials. Its socket is one user's trust domain ([0027](0027-trust-boundaries-in-phase-1.md)); its remote listener serves scoped tokens ([0049](0049-remote-listener.md)). R1.16 marks every snapshot local until it is published.

## Decision

1. **The daemon pushes through jj-lib's `push_refs`**, on a transaction started from the planned repository and dropped, off the repository thread and without the create lock, under a per-(repository, remote, branch) lock. A plan job before it and a record job after it run on the repository thread under the create lock shared. The plan and the push load the repository at its operation over freshly opened stores, because jj-lib's git backend reads the git configuration once: a remote added while the daemon runs must count.
2. **Credentials are the user's git's, in the daemon's environment**, with every prompt disabled (`GIT_TERMINAL_PROMPT`, `GCM_INTERACTIVE`, `SSH_ASKPASS_REQUIRE`, OpenSSH batch mode and keep-alives), HTTPS low-speed limits, tracing off, and a request timeout (`[publish] timeout`). Failures are classified from git's output, the lines jj-lib passes to its callback included, as auth, unreachable, not found, too old or other; stderr is redacted and capped. A push that outlives its request keeps its branch's lock and is recorded if it succeeds.
3. **The branch is named from the change id** (`[publish] branch_prefix`, `reef/` and 12 letters), so an amendment publishes to the same branch, unless the caller names one. The record sets a local bookmark and a tracked remote bookmark at the pushed commit, as `jj git push --change` does, in one operation of kind `publish`.
4. **The range is what jj's CLI checks**: the change's commit and its ancestors that no remote bookmark of the remote reaches. Reef refuses an empty change, and any commit in the range that is undescribed, conflicted, divergent, without author or committer identity, authored by Reef's default identity, or another active workspace's working copy; and more than 1,000 commits.
5. **The lease always applies**, on the remote bookmark's position, "must not exist" when Reef has none. A non-fast-forward update is allowed without `force` only when the branch's commit's change id is the change id of the published commit or of a commit in the range (never "a change in `::C`", which includes trunk). `force` lifts only that rule and the local-bookmark rule; it is recorded (`FORCED`, " (forced)"). Trunk's branch, the remote's HEAD branch, a branch at an immutable commit, and git's checked-out branch are never targets.
6. **A publish is not undoable.** Undoing the bookmarks would leave the push in place.
7. **R1.16's flag is cleared by publish, and derived by the reindex**, by one rule: a snapshot has left the machine when a remote bookmark reaches its commit, or a commit of the same change with the same tree (a describe or sign-off rewrote it before the push); there is no publications table. The operation and its bookmark effects are the record.
8. **No lifecycle transition.** Review on the host is not Reef's review; R3.09's observed landing still records a change that reaches `trunk()`.
9. **One push path.** R3.17 calls the same plan, push and record with a landing mode (the destination's branch, fast-forward only); R4.14 replaces the subprocess inside the push.
10. **Socket only.** `PublishChange` is refused to every remote caller (`Rule::SocketOnly`).
11. **The pull-request command is an argv** from a host table (GitHub, GitLab, Bitbucket, Codeberg, and configured self-hosted GitHub and GitLab hosts), with a URL beside it; clients quote it for `next`. Reef opens no pull request.
12. **`signoff` on describe and publish** adds the daemon identity's `Signed-off-by` trailer once, only when asked, never with the default identity; publishing refuses the default identity altogether (`IDENTITY_UNSET`), and `reset_author` rewrites a commit made before it was set.
13. **No checks gate yet**: no hook runs (`--no-verify`), and a gate evaluated by the repository's policy is a follow-up.

## Consequences

- `GitService` is API revision 29: `PublishChange`, `DescribeChangeRequest.signoff` and `reset_author`, `OPERATION_KIND_PUBLISH`. `reef publish`, `reef describe --signoff --reset-author`, and MCP's `publish_change` (raising `tools/list`'s bound to 22,400 bytes).
- [docs/publishing.md](../publishing.md) documents the command, every refusal, the lease, credentials and the host table; the threat model gains S-166 to S-176.
- Each publish loads the repository again over new stores: a few milliseconds to tens on a large repository, which the push dominates.
- A hung git cannot be killed (jj-lib owns its process); it holds one blocking thread and its branch's lock until it exits. No longer so: see the amendment of 2026-12-30.
- Follow-ups: a policy or checks gate, stacked pull requests, remote-listener tokens that may publish, forwarding the client's SSH agent.

## Amendment, 2026-12-30 (R4.14): git under a guard, and what happened to a push

This replaces the request timeout and the lock of decision 2, the last sentence of decision 9, and the consequence "A hung git cannot be killed".

- **The daemon runs a fetch's and a push's git under a guard**, a mode of the `reef` binary that jj uses as its git executable. It puts git in a session of its own and ends the whole group at `[publish]` or `[fetch] timeout`, past `[git] memory_limit`, past 64 MiB written to the daemon, when the daemon stops and when it dies. It reports why it ended git in a file, so the reason is never read from git's words. It does not start git when it cannot write that file, and only a line in it, never a missing one, proves that git did not run. A branch is free when git ends. When the guard itself is killed, the daemon ends what it left before it reads the branch again; guard and daemon killed at the same moment leave git to end by itself.
- **Two bounds, not one.** `[git] memory_limit` bounds what git and its helpers hold: three quarters of what the daemon may use by default, the machine's memory or a lower cgroup limit, with no floor above that. A fixed 4 GiB ended a healthy push of 3.9 GB on a machine with room for it, and a floor on a small machine would leave the limit above all it has. What git writes the daemon has its own fixed bound, since that memory is the daemon's. Reef passes git no `pack.windowMemory`: the error names it.
- **Nothing prompts, on any path.** git has no terminal, so a credential helper or ssh command that opens `/dev/tty` fails at once, a daemon run in the foreground included, where it used to get through. A helper that stores the credential, or an SSH agent, works as before. One rule, with no path where a child escapes the guard.
- **A push ends done, not done or unknown.** Git's own word on the ref settles it: updated or up to date is done, rejected is not done (one push URL), and so is git never running, failing to connect or log in, or finding no repository at the one push URL's path. Git's words count only when it ran to its own end, and then its last `fatal:` line, since over ssh the server writes to the same stream. Any other end reads the branch: at the pushed commit is done, anything else is unknown, an unchanged branch included, because a server that has the push goes on after its client has gone. The daemon does not read the branch before a push, so a push URL that cannot be read publishes. It reads once after a refusal by the remote, and after a refused lease for a commit an earlier push may have put there, because curl sends a push again when its connection closes before the answer: at the pushed commit is done. A branch that cannot be read leaves the refusal standing and says so. The landing worker tries an unknown push again by itself; nothing else does. A fetch is tried once more after a dropped connection.
- **A push is written down before git runs** (`push_attempts`) until one of its branch is recorded, or git says it changed nothing. The remote's refusal and "no repository at that path" do not say that for good, since either can answer a second copy while the first is still applied: the push is kept. A later push or fetch that finds the commit on the remote records it, so a lost answer followed by an amend does not leave the change divergent. A fetch never waits for a running publish.
- R4.14's own git engine, for a machine without git, is a later change of the same ticket; this one keeps git.

## Amendment 2, 2026-12-30 (R4.14): Reef's own fetch

This ends the last sentence of the first amendment.

- **git stays the engine where it is installed**, and nothing about that path changed. Reef's own code (`reef_lib::git_wire`) runs only when the daemon finds no git on its `PATH` and the person named none in `[gc] git_executable`. It is chosen once, before anything connects. A named git that is missing is an error, not a reason to use the other engine.
- **It fetches; it does not push yet.** Publish and landing push need git until the same code can push.
- **It runs as a process under the same guard**: the daemon's own binary in git's place. The deadline, the memory limit, the output bound, the daemon's stop and its death end it, its credential helpers and its `ssh` as they end git, with the same reasons. A hostile pack can exhaust that process's memory, not the daemon's.
- **That process never holds a lock of git's.** It is killed with no warning, and a `packed-refs.lock` it left would stop the repository; a list of locks to remove afterwards could name another process's. So it fetches, checks and admits the objects and answers with the commits the remote has. The daemon moves the refs, on the repository's thread, as it makes its other ref edits; no timeout, limit or cancel applies, and a shutdown waits for it. The daemon holds the fetch's directory and its `.keep` until the refs name the commits. A daemon that dies between the two leaves objects and no refs: the next fetch finds the commits complete, moves the refs and removes the directory.
- **A setting it cannot honour stops the fetch and is named.** `git_wire::settings` holds the table of known settings. A setting under `http.*`, `credential.*`, `remote.*`, `url.*`, `ssh.*`, `protocol.*` or `transfer.*` that applies and is not in it counts as one it cannot honour. Ignoring one could send a fetch around a company's proxy or without a certificate it needs. What depends on the URL (a proxy variable, `~/.netrc`, a URL-scoped setting) is asked again of each URL a redirect leads to.
- **gitoxide, at jj-lib's version (0.90).** It gives the protocol, the negotiation and the pack. gitoxide 0.91 can be taken only with jj-lib's own upgrade; what 0.91 adds here, a fix for proxies in a client Reef does not use, costs nothing.
- **Its own HTTP client**, on hyper and rustls with ring: `cargo deny` allows no OpenSSL, and gitoxide's curl client stops for ever when a server answers before an upload ends, which a push will meet. SSH is the user's `ssh` program.
- **Its own connectivity check**: gitoxide moves a ref to a pack that lacks a file. What an existing ref reaches is taken as complete, as git takes it.
- **A pack is checked before it joins the repository.** Each fetch takes it into a directory of its own beside `objects` (`reef-incoming-<pid>-<n>`), which reads the repository's objects as an alternate, as git quarantines a push. The daemon holds a lock on that directory alone, so a remote that hangs delays no other. The process that fetches cannot clean up after itself when it is ended, so the daemon removes the directory, with the `.keep` it had moved in, and the next fetch removes one nothing holds.
- **A small fetch is written loose, as git writes it** (`fetch.unpackLimit`, `transfer.unpackLimit`, 100 objects by default), and the daemon opens the repository on a new store once its store has no room for the packs there. gitoxide fixes that room, 32 packs or a tenth more than it found, when a store opens, and jj-lib gives no way to ask for more. Without both, the 33rd fetch and every one after it failed: with no git, nothing merges packs.
- **Nothing collects what these fetches write.** That needs `git gc`, which a machine without git does not have ([rebasing](../rebasing.md#without-a-git-program) says what that costs).
- **A commit is here only with its history.** gitoxide asks a server for nothing under a commit that is present, so Reef runs gitoxide's negotiation itself and counts a commit as known only when it is connected to what the refs reach, as git's `rev-list --not --all` does. A tip a ref names needs no walk. Loose objects are written blobs, trees, then commits parents first and tags after their targets.
- **A pack and its index are synced before they are named**, and the directory after, as git syncs packs by default; loose objects where `core.fsync` asks. Refs are gitoxide's writes and are not synced.
- **A password in the remote's URL is the answer to a 401** from the URL's own scheme, host and port, never sent before one. gitoxide would send it with the first request.
- A shallow or partial repository, a remote on this machine's disk and `git://` are refused: each needs more of git than a fetch over HTTPS or SSH.

## Alternatives considered

- **`push_updates` plus Reef writing jj's fetched-ref namespace**: duplicates jj-lib's private bookkeeping.
- **Pushing on the repository thread**: a slow remote would hold every write to the repository.
- **Running `git push` in the CLI**: the MCP server and the SDKs would each need their own, and the record would not be atomic with the push's view.
- **gitoxide now**: R4.14's work; jj-lib does not push through it yet.
- **Forwarding the client's SSH agent**: a follow-up, needed only for remote callers, which are refused.
- **jj's `push-` prefix**: `reef/` says which tool made the branch and is configurable.
- **An untracked remote bookmark only**: a tracked remote bookmark without a local one reads as deleted to jj, and `jj git push --deleted` would delete the branch.
- **Force-with-lease everywhere**: would let an agent replace any branch Reef has seen, including a person's or a reviewer's commits.
- **Fast-forward only**: every amendment, the normal way to answer review, would need `force`.
- **A `publications` table**: a migration for audit beyond GC's window, which no other write has.
- **Recording `PROPOSED`**: a pull request is the host's review, not Reef's.
- **Any `write` token may publish**: would hand a remote token the user's git credentials and the host's CI.
- **Opening the pull request through the host's API**: Reef would need host credentials.
- **A `--checks` flag**: a flag the agent chooses is not a gate.
- **An `Operation.publication` field**: the bookmark effects already say where it went.
