# Quickstart

## What you get

Reef gives each coding agent its own workspace: a copy-on-write copy of your git or jj repository, leased to one process and snapshotted after every write. When the agent exits or dies, its last edits land as a jj change and the directory is reclaimed. Nothing is lost, and no worktree is left behind.

This page takes about ten minutes. The example repository is [`pillarjs/path-to-regexp`](https://github.com/pillarjs/path-to-regexp); any git or jj repository works. Output is from macOS, trimmed to the lines that matter (`...` marks the rest); the same steps were run on Linux with kernel overlayfs and with fuse-overlayfs, and the page says where Linux differs.

## Install

If you already run Reef 0.5 or earlier, read [Upgrading from 0.5](../CHANGELOG.md#upgrading-from-05) before you replace the binaries or run `reef backup`: the old `reef backup` can delete files. From 0.4 or earlier it says which steps of [Upgrading from 0.4](../CHANGELOG.md#upgrading-from-04) to add; from 0.3, read [Upgrading from 0.3](../CHANGELOG.md#upgrading-from-03) as well, from 0.2, [Upgrading from 0.2](../CHANGELOG.md#upgrading-from-02) too, and from 0.1, [Upgrading from 0.1](../CHANGELOG.md#upgrading-from-01) too.

```sh
curl -fsSL https://raw.githubusercontent.com/reef-vcs/reef/main/install.sh | sh
reef --version
```

```text
reef install: downloading reef 0.6.0 for aarch64-apple-darwin
reef install: installed reef 0.6.0 (8286cd5cd828, aarch64-apple-darwin) in /Users/you/.local/bin
reef install: /Users/you/.local/bin is not on PATH; add this line to your shell's profile:
  export PATH="$HOME/.local/bin:$PATH"
reef 0.6.0 (8286cd5cd828, aarch64-apple-darwin)
```

The installer checks the tarball against the release's `SHA256SUMS`, never prompts, and never uses `sudo`. `REEF_VERSION=0.6.0` pins a release and `REEF_INSTALL_DIR` installs elsewhere. Or install with `brew install reef-vcs/tap/reef`, or `cargo binstall --git https://github.com/reef-vcs/reef reef-vcs reef-daemon`, or build `main` from source with `cargo install --locked --git https://github.com/reef-vcs/reef reef-vcs reef-daemon` (Rust 1.97.1 or later). Install both: `reef` runs the daemon from `reef-daemon`, beside it or on `PATH`. The tarballs and the formula carry shell completions; `reef completions zsh` prints them too. The binaries are not signed yet. From 0.1.0, the release workflow attests each tarball's build provenance: with a logged-in `gh`, `gh attestation verify reef-<version>-<target>.tar.gz --repo reef-vcs/reef` checks that a tarball was built by this repository's release workflow. The Linux binaries are static and run in any container.

Reef needs macOS 13 or later on APFS, or Linux with kernel overlayfs (a daemon with `CAP_SYS_ADMIN`, typically root in a VM or container) or `fuse-overlayfs` on `PATH`, or btrfs or XFS for reflinks. A root daemon makes every client of its socket root and runs store builds as root, so use the kernel tier in a VM or container dedicated to the agents, and give it a state directory of its own (`REEF_STATE_DIR=/var/lib/reef`, say): it refuses one another user owns, such as yours under `sudo -E`. Anywhere else it copies, which works but is slow on large trees. In a container, put the state directory on a volume: kernel overlayfs cannot stack on the container's own overlay filesystem, so without one Reef uses fuse-overlayfs. Reef doesn't need `jj`: `reef status`, `reef log`, `reef diff` and `reef undo` show and revert what agents did. If you use [jj 0.47](https://github.com/jj-vcs/jj/releases/tag/v0.47.0), the version Reef is built on, or 0.46, it works in your checkout alongside Reef.

## Start the daemon

Any `reef` command starts the daemon if it is not running. To start it yourself:

```sh
reef daemon start
reef daemon status
```

```text
reef: started daemon (pid 5691)
socket:            /Users/you/Library/Application Support/reef/daemon.sock
state_dir:         /Users/you/Library/Application Support/reef
...
backends:          overlayfs (unavailable: overlayfs is Linux only), ..., apfs (apfs), ..., copy (apfs)
```

The state directory holds the daemon's database, logs, and base cache. On Linux it is `~/.local/state/reef`, with the socket under `$XDG_RUNTIME_DIR` when that is set. Workspaces go in `~/.reef/<first 8 hex of the repository id>/<workspace id>`, on macOS and Linux: a short path with no space, so unquoted shell use and sockets inside a workspace work. `reef config show` prints the `[workspace] root` in use; a daemon given its own `REEF_STATE_DIR` keeps workspaces inside it. `reef daemon stop` stops it.

## No setup

There is no setup step. In a git checkout, the first `reef` command registers the repository and initializes jj alongside git:

```sh
git clone https://github.com/pillarjs/path-to-regexp.git ~/src/path-to-regexp
cd ~/src/path-to-regexp
reef ws run -- true
reef repo list
```

```text
reef: registered /Users/you/src/path-to-regexp and initialized jj alongside git
ID                ROOT                             COLOCATED  REGISTERED
27454214f4ebdade  /Users/you/src/path-to-regexp    true       2026-10-23T20:02:27.803Z
```

That added a `.jj/` directory and one line, `/.jj/`, to `.git/info/exclude`, so `git status` stays clean. `git` keeps working as before. To undo it: `reef repo forget .` and `rm -rf .jj`. `reef repo register` does the same registration explicitly.

Reef starts each new workspace on your default branch: `main`, else the branch `origin/HEAD` names (`git clone` sets it), else `master` or `trunk`, else the same on `origin`. Here that is `master`. In a repository with none of these, a workspace starts on top of your checkout's own uncommitted state, and `reef ws create` and `reef ws run` say so; pass `--new-on <branch>` there.

## Run an agent in a workspace

`reef ws run` creates a workspace, runs a command in it, keeps the lease alive while the command runs, and releases the workspace when it exits. Reef does not start or configure the agent; it runs whatever you give it.

```sh
reef ws run --purpose "add a usage note" -- claude --permission-mode acceptEdits \
  -p "Create NOTES.md with two short lines: what this library does, and the one function most callers use."
```

From another terminal, while it runs, `reef ws list`:

```text
ID                STATE   CHANGE    OWNER                                  LEASE     BACKEND  ATTENTION  PATH
28a325ae9b734048  active  pursxlpq  you@laptop:16849                       29m left  apfs     -          ~/Library/.../ws/28a325ae9b734048
```

The agent works in that path. Inside a workspace, `REEF_WORKSPACE` names it, and `reef here` prints the workspace, its change, its lease, and what to do next. When the agent exits, its edits are a jj change. Look at it from your checkout:

```sh
reef diff -r pursxlpq
```

```text
diff --git a/NOTES.md b/NOTES.md
...
+++ b/NOTES.md
@@ -0,0 +1,2 @@
+path-to-regexp turns Express-style path strings like `/user/:name` into regular expressions for route matching.
+Most callers use `match(path)`, which returns a function that tests a URL path and yields its named params.
```

A workspace whose agent changed nothing leaves no change behind.

## Look at what changed

These work from your checkout, or inside a workspace, where `@` is the workspace's change and each command snapshots it first:

```sh
reef status
reef log --limit 10
reef show pursxlpq
reef diff --symbols -r pursxlpq
reef op log --limit 5
reef history src --since 7d
reef explain src/parser.py --lines 40
reef status --at 1h
```

`reef status` lists a workspace's changed files, or the repository's state outside one; `reef log` lists the changes in view, newest first; `reef show` prints one change and the paths it changes; `reef diff --symbols` lists the functions, classes and other definitions a change added, removed, changed or moved, with where the changed ones are called, and `reef diff --expand <name>` shows one of them line by line; `reef op log` lists what agents did, newest first, with the agent that did it, `reef history <path>` (or `--symbol <name>`) lists the changes that touched it, who wrote them and whether they landed, `reef explain <path> --lines N` names the change, agent and instruction behind a line, and `reef op watch` prints operations as they are recorded (`--kind describe --count 1` waits for one describe). `--at 1h` (or `--at-op <op>`) reads as of then, from the operation log. `reef undo <op>` reverts one operation, and marks any change you built on what it takes back for its owner (an agent undoes only its own operations; [undo](undo.md)), and `reef describe -m <text>` sets a change's description. Revisions are jj revsets: a change id prefix, a bookmark, `trunk()`. Each command prints brief JSON when piped (`-o json` for every field), and `reef file read -r <rev> <path>` prints a file at any revision without checking it out.

## Bring a change up to date

When trunk moves on the remote while an agent works, from inside its workspace:

```sh
reef rebase
```

It fetches trunk's branch, moves the change onto trunk's head, and updates the workspace's files, keeping its own edits. A conflict is written and shown (`next` is `reef conflict show`); `reef undo` takes the rebase back. `reef here` says when a workspace's change is behind trunk. [docs/rebasing.md](rebasing.md) has every rule.

## Publish a change for review

To get a change onto a branch of your git remote as a pull request, set the daemon's identity once (commits are authored as it, and the default `reef <reef@host>` is refused), in the daemon's `config.toml` (`reef config show` prints its path):

```toml
[identity]
name = "Pat Example"
email = "pat@example.com"
```

Restart the daemon (`reef daemon stop`; the next `reef` command starts it). Then, from inside a workspace:

```sh
reef ws run -- sh -c 'echo note >> README.md && reef publish -m "Add a note"'
```

`reef publish` snapshots and describes the change, pushes it and any ancestors the remote lacks to `reef/<change id>` on `origin`, and prints the command that opens the pull request on GitHub or GitLab as `next`. Publishing it again after more edits updates the same branch. It refuses an empty, undescribed, conflicted or divergent change, never pushes to trunk's branch, and never overwrites a branch someone else pushed to without `--force`. [docs/publishing.md](publishing.md) has every rule.

## Watch the fleet in a browser

```sh
reef ui
```

`reef ui` opens the web UI in your browser at a name of the daemon's run, `http://<16 hex>.reef.localhost:17333` (`[ui] listen` in `config.toml` moves the port, and a daemon in another state directory gets one of its own), on a new session, live from the daemon's operation and presence streams. It reads every registered repository. What it changes is a person's: your passkeys, your sign-offs (each approved with a passkey), your declines, comments and answers, and where you last looked. It opens on the **inbox** ([docs/inbox.md](inbox.md)): what needs you now across every repository (an agent's help request, answered in place; a proposal waiting on your sign-off; a landing that came back; a conflict or a workspace waiting for a person), what you are watching, and what landed since you last looked. Below it, every repository is a card with its latest operation and the agents working in it; each repository has four tabs, with the activity scrubber under them:

- **Smartlog**: the changes in view as a graph, stacks hanging off trunk, each with its state, bookmarks, workspaces and the agents on it. Select one for its description, files and who wrote it.
- **Workspaces**: who is doing what, and what is stuck. Each agent is a card with its workspaces, current change and what it is doing; the Workspaces table lists each active workspace with its owner, agents, change, changed files, disk use beyond its base, lease and last snapshot. A lease reads healthy (`heartbeating`) while its holder renews it (`reef ws run`, `reef mcp` and `reef ws create` do), idle (`not heartbeating`) when nothing ever renewed it (a `reef ws create --hold-while none --lease 24h` holder relies on the lease's length), and unresponsive (`missed heartbeats`) when a holder that was renewing it stopped. Workspaces that end and agents that leave keep their rows until you hide them.
- **Activity**: the operation log as a live feed. One agent's snapshots and edits in one workspace are one row while no more than 5 minutes apart, and so are one user's `jj` commands in one jj workspace; every other operation is a row of its own. Every count on the page is exact, and in developer mode the page prints the `reef op log` command that lists the same operations. While you scroll down or work in the table, new operations wait behind a count instead of moving the rows. Select a row for the operation's details and what it changed. A switch at its top shows the **landed history** instead: what is on the trunk, newest first, each change with who wrote it, why and what evidence landed it. With a passkey, a selected operation has **Undo**, and a landed change has **Revert**.
- **Inbox**: the inbox for that repository, and each proposal's page: its intent, evidence and symbol diff, with Accept, Decline and Comment ([docs/proposals.md](proposals.md#reviewing-in-the-web-ui)).

Settings, at the top right, turns on developer mode, which shows ids, the CLI commands behind each page, revsets and exact times. It also links to the **Passkeys** page, where you add a passkey for your identity and copy the line that pins it in a repository's policy. With a passkey, **Sign off** on a change's detail panel signs it off with one touch ([docs/identity.md](identity.md#passkeys-and-verified-presence)).

Every page takes `?at=<operation>` to show the repository as of then, frozen; the scrubber moves the page you are on to any operation it has loaded, by arrow keys, by dragging along its time axis, or by a time. Built from source, the binaries embed a placeholder page unless `just web-build` ran before `cargo build`; released binaries embed the app.

## Set up your agent

So that an agent starts in a workspace without being told, write Reef's instructions into the repository:

```sh
reef init
reef init --user
```

```text
$ reef init
wrote AGENTS.md
$ reef init --user
wrote CLAUDE.md
wrote .claude/skills/reef/SKILL.md
wrote /Users/you/.claude/skills/reef/SKILL.md
```

`reef init` writes `AGENTS.md`, which most agents read, and each agent's own files when the repository shows that agent is used or the agent runs `reef init`: `CLAUDE.md`, a skill and `.mcp.json` for Claude Code, a rule for Cursor, and a skill in `.agents/skills` with an MCP entry (`.codex/config.toml`, `opencode.json`) for Codex and opencode. `--user` also writes each of those agents' user-level files, for every repository on this machine, when the agent has been used here (its directory, such as `~/.codex`, exists), and turns on its files in this repository. `--agents` names agents instead of detecting them. `--local` writes only files git does not show, for trying Reef in a team's repository ([below](#try-reef-in-a-shared-repository)). `reef init --check` exits 3 when a file is stale, for CI. `reef guide` prints the same text to paste into any other agent's instructions. Aider and Gemini CLI read `AGENTS.md` only when their configuration names it.

To set an agent up once for every repository instead, use its install line. Each assumes `reef` is installed and on `PATH`; none downloads anything else. A plugin installs the release that matches the tag it names, and a new Reef release brings a new one.

| Agent | Install line | What it gets |
| --- | --- | --- |
| Claude Code | `claude plugin install reef --marketplace reef-vcs/reef` | the skill, Reef's MCP server, and hooks that declare the files it edits for `reef presence watch` |
| Codex | `codex plugin marketplace add reef-vcs/reef && codex plugin add reef@reef` | the skill and Reef's MCP server, from the vendor-neutral Agent Plugins tree |
| opencode | `reef init --agents opencode --user` | the skill in `~/.agents/skills` and Reef's MCP server in `~/.config/opencode/opencode.json` |
| Cursor | `reef init --agents cursor` | the rule, in the repository |
| any MCP client | `io.github.reef-vcs/reef` on the [MCP registry](https://registry.modelcontextprotocol.io), or a `.mcpb` bundle from the release | Reef's MCP server, with its own `reef-daemon` beside it |

A Claude Code session that has the plugin and a repository's `.mcp.json` from `reef init` would get Reef's server twice, and every tool listed twice. `reef init` still writes `.mcp.json`, which is for everyone working in the repository, but on a machine with the plugin it says so: decline `.mcp.json`'s `reef` server when Claude Code asks, or add `"disabledMcpjsonServers": ["reef"]` to `.claude/settings.local.json`, which stays on this machine.

With Claude Code, a second plugin makes its worktrees (`claude --worktree`, subagents with `isolation: worktree`) Reef workspaces instead of git worktrees: `claude plugin install reef-workspaces --marketplace reef-vcs/reef`. A workspace has no `.git` and its work is a jj change, not a branch; read [the workspace provider contract](workspace-provider.md) first.

With Claude Code, `reef init` also writes `.mcp.json`, which starts `reef mcp`: Reef's API as MCP tools ([ADR 0035](adr/0035-mcp-server.md)). Claude Code asks before it starts a project's server. The tools default to the workspace or repository Claude Code was started in. An agent without a shell reads and edits files through them (`read_file`, `edit_files`), and `wait_for_operations` waits for another agent's describe or edit. For another harness, add `reef mcp` as a stdio server in its MCP configuration.

### Try Reef in a shared repository

In a team's repository, `AGENTS.md`, `.mcp.json` and the other agent files belong to the team. Committing Reef's edits to them sets Reef up for everyone, with an MCP entry that fails for anyone without Reef installed. When plain `reef init` edits a file git tracks, its output names that file and any shared file it created, and ends with `next: reef init --local`.

To set Reef up for yourself only, undo those edits, delete the files the hint names, and run `reef init --local`:

```text
$ reef init --local
skipped AGENTS.md (no untracked variant; Reef's skills carry the guide)
wrote CLAUDE.local.md
wrote .claude/skills/reef/SKILL.md
skipped .mcp.json (Claude Code has no untracked project MCP file; run `claude mcp add --scope local reef -- reef mcp` instead)
wrote .agents/skills/reef/SKILL.md
wrote /Users/you/.codex/config.toml
updated .git/info/exclude
```

`--local` never edits a file git tracks. It also skips a file inside a submodule or another nested git repository, initialized or not, which this repository's ignore list cannot hide. Each file it writes in the repository gets a line in `.git/info/exclude`, which git never commits, and Reef's snapshots skip those files too. A committed `.gitignore` rule that re-includes a file, such as `!*.local.md`, outranks `.git/info/exclude`: git then still shows the file, and the output's `hint` names it and the rule. It writes for the agents the repository shows, the agent that runs it, and each agent whose directory is in your home directory (such as `~/.claude` or `~/.codex`):

| Agent | Instructions | MCP server |
| --- | --- | --- |
| Claude Code | `CLAUDE.local.md` and `.claude/skills/reef/SKILL.md` | none: run `claude mcp add --scope local reef -- reef mcp`, or install the plugin |
| Codex | `.agents/skills/reef/SKILL.md` | `$CODEX_HOME/config.toml` (`~/.codex/config.toml`) |
| opencode | `.agents/skills/reef/SKILL.md` | `~/.config/opencode/opencode.json` |
| Cursor | `.cursor/rules/reef.mdc` | none |

`AGENTS.md` has no untracked variant, so `--local` leaves it alone. Claude Code keeps a project's MCP servers for one user in `~/.claude.json`, which Reef does not edit. Codex and opencode have no project configuration file for one user, so their MCP entries go in your user configuration and apply in every repository on this machine. `--local` writes that file only when the agent's directory (`~/.codex`, `~/.config/opencode`) exists or `--agents` names the agent, so a repository that shows Codex does not set up Codex for someone who does not use it. Otherwise the file is skipped, and the reason names the command that writes it, such as `reef init --local --agents codex`. `--user` adds each agent's user-level skill as well. `reef init --check --local` checks the same files.

The files `--local` writes in the repository are not in Reef's snapshots, so a Reef workspace has none of them. An agent started inside a workspace, such as with `reef ws run -- claude`, does not read `CLAUDE.local.md` or the project skills. For an agent you start in a workspace, install Reef's plugin, or add the user-level skill with `reef init --local --user`. Codex and opencode still get their MCP entry, which is in your user configuration.

## Watch it reclaim

A workspace whose agent stops heartbeating is reclaimed: a final snapshot, then the directory goes. `reef ws create` renews a lease while the program that ran it runs, here your terminal, so pass `--hold-while none` to keep only the lease. Make one with a one-minute lease, write a file, and walk away:

```sh
cd "$(reef ws create -o text --lease 1m --hold-while none --purpose 'reclaim demo')"
echo "notes from an agent that went away" > NOTES.md
cd ~/src/path-to-regexp
```

The lease has a five-minute grace period (`lease.grace`) after it ends. About six minutes later:

```sh
reef ws list --all
reef file read -r tmvnprqw NOTES.md
```

```text
ID                STATE      CHANGE    OWNER       LEASE             BACKEND  ...
4de211219c73788b  reclaimed  tmvnprqw  you@laptop  ended (expired)   apfs     ...
notes from an agent that went away
```

The same happens to an agent killed with `kill -9` in the middle of `reef ws run`: nothing heartbeats its lease, and what it wrote is in the final snapshot.

## Two agents on one change

Two workspaces can edit the same change: `reef ws create --change <id>`. Once both have written, the change is divergent: two versions of it, both kept.

```sh
reef ws create --change ztxnkruw --purpose "agent B"
reef ws list
```

```text
ID                STATE   CHANGE    ...  ATTENTION  ...
36ec39108499b805  active  ztxnkruw  ...  divergent  ...
be530c94842cd504  active  ztxnkruw  ...  -          ...
```

Nothing is lost, and `reef here` in the divergent workspace names the command that lists both versions:

```sh
reef log -r 'change_id(ztxnkruw)'
```

Abandon the one to drop with `reef abandon <commit id>`; the workspace on it moves to the other.

## A workspace on another's change

A workspace can start on top of another change: `reef ws create --new-on <commit>`, such as a reviewer's workspace on a change an agent pushed. When a write of the change below rewrites it, a snapshot, a describe, an abandon or a rebase, jj rebases the workspace above onto the new commit, and Reef checks the new files out there: what it builds and tests is the change below as it now is.

The moved workspace is told. `reef here` and `reef status` print who moved its change, how many times, and the command that shows what changed under it:

```text
Base moved: Workspace 36ec39108499b805 (bob@reviewer) moved this change once since 18:49 UTC (last: abandon of change qwkr…, op e1d0…); see what changed under you: reef diff --from 2ff00516… --summary
```

And `reef here` in the workspace below names who is built on its change, before any edit. The notice ends when the moved workspace's own write moves its change (`reef rebase`, `reef ws move`), when its change is abandoned, or when it is released. Nothing is refused: the move happens either way, and the moved workspace can go on from the new base or rebase off it.

## Shared dependency stores

Twenty workspaces should not mean twenty `node_modules`. Declare a store in `reef.toml` and commit it; Reef reads `reef.toml` from the commit a workspace starts on, not from disk.

```sh
cat > reef.toml <<'EOF'
[[store]]
name = "node_modules"
lockfile = "package-lock.json"
mount = "node_modules"
build = ["npm", "ci", "--ignore-scripts"]
EOF
git add reef.toml && git commit -m "Share node_modules between agent workspaces"
reef store build node_modules
reef store list
reef ws run -- npm run build
```

```text
added 222 packages, and audited 223 packages in 2s
built store node_modules 9571f160d298 at ~/Library/.../stores/node_modules/9571f160d298.../node_modules
NAME          LOCKFILE      SIZE     IN_USE  BUILT                     PATH
node_modules  9571f160d298  151 MiB  0       2026-10-23T20:09:01.140Z  ~/Library/.../node_modules
> path-to-regexp@9.0.0 build
> Running "tsc --build"...
```

The daemon runs the build once per lockfile, seals the result read-only, and mounts it into every workspace whose lockfile matches. A workspace whose lockfile has no build, or whose tree puts a file or symlink at or above a store's mount path or a directory at it, is created without that store and marked `store-missing`, so an agent can install its own dependencies; `reef ws create` names the `reef store build` to run in `next`, and so does `reef here` in that workspace until the store is built, then the `reef ws move <id> --change @` that mounts it. A built store its tree blocks gets a hint naming its mount path, what to remove (the blocking file or symlink, or the whole directory at the mount path, even when empty), and the move that mounts it once that is gone; when an unbuilt store is also missing, the hint adds the snapshot and each build to run before that move. `--require-stores` fails instead. The mount is a read-only bind mount when the workspace is on kernel overlayfs (Linux as root), and a symlink otherwise (macOS, fuse-overlayfs).

## Builds share the machine

Five agents building at once would each start one compiler per core. The daemon bounds them together: `reef ws run` hands cargo the daemon's jobserver, sets job counts for tools without one (`RUST_TEST_THREADS`, `NEXTEST_TEST_THREADS`, `GOFLAGS -p`) only where nothing already sets them, and runs the command at `nice` 10. A lone build still gets the whole machine. `reef daemon status` shows the jobs, the builders and the tokens free; `ws run`'s `--no-build-limit` flag runs one command without it. [docs/build-limit.md](build-limit.md) has the details, including the one case where it withholds the jobserver (a crate that hands it to macOS's old `make`).

## Move a workspace

A workspace can move to another change and keep its lease, path, and stores: `reef ws move <id> --new-on master`, or `--change <id>` to edit an existing one.

## Backup and restore

```sh
reef backup ~/reef-backup
reef daemon stop
reef restore --force ~/reef-backup
reef daemon start
```

```text
backed up the database and 1 repository (159 files, 1.8 MiB) to /Users/you/reef-backup in 0.0s
stopped daemon (pid 5691)
restored the database and 1 repository from /Users/you/reef-backup; 2 active workspaces kept, rematerialized when the daemon starts
reef: started daemon (pid 14602)
```

A backup is the daemon's database and each repository's jj store, taken while agents keep writing. On a new machine, `reef restore` needs no `--force`, but takes `--root <the repository's root>`, with `--repo` if the backup has several: without it there is no working copy, and the daemon cannot open the repository. On this machine, `--force` replaces the current state and goes back in time. A restore writes the backup's `config`, refs, `packed-refs` and `HEAD` over a `.git` that is there, without `--force` too where the database and `.jj/repo` are gone. No commit loses its only name by it: what a ref or `HEAD` named before is kept under `refs/reef/replaced/<time>/`, where `git gc` leaves it and jj does not look. `reef restore` names that place; `git branch <new-name> <ref>` brings a commit back, and `git update-ref -d` removes a ref once you do not need it, which Reef never does. A file of the backup that is damaged is not restored, so a good copy the repository has, under this name or in a pack, stays in use; where the restore makes the `.git` anew, a damaged pack or pack index is restored all the same, since there is no other copy. `reef restore` names each damaged file, and each damaged `multi-pack-index` or commit-graph of yours with the command that writes it again. It also names what a killed restore left behind: remove that once no restore is running. After a restore, leases get a grace period before anything is reclaimed. A `.git` that is a symbolic link is backed up as the directory it leads to, and restored into through the link. A link further inside it is copied as a link, so the backup does not hold what is there. Where the repository's data belongs (anything in `.jj/repo` or the stored artifacts, and `.git`'s `objects`, `refs`, `reftable`, `packed-refs`, `HEAD` and `shallow`), `reef backup` lists such a repository as not copied, and `reef restore` refuses such a link before changing anything. Any other link is restored as a link, unless a live file, directory or different link is in its place, which is kept; `reef restore` names both cases. `reef restore` also refuses a backup inside a repository's `.jj/repo`, and a `.git` that links into it; if it fails after it has begun, it says so and names what it set aside. `reef backup` refuses a daemon of 0.5.1 or earlier: follow [Upgrading from 0.5](../CHANGELOG.md#upgrading-from-05) before you stop it.

A repository the backup cannot read, one with a damaged or missing `.jj/repo/op_heads` for example, does not stop the others. Nor does one whose copy would lack its newest operation, that operation's view, or its git `objects` directory. `reef backup` copies the rest, lists each one it left out in the manifest's `missing` with the reason, names them on stderr and exits 8. A script tells a partial backup from a full one by the exit code, or by `missing` not being empty. That does not show the commits are all there: it must also check that no repository has a `left_out` (below). `reef restore` names the missing ones (in its own `missing`) and leaves them as they are on disk. A partial backup's manifest has `version: 2`, so a reef from before this refuses it (`is backup format 2`) rather than restore it as a full one; full backups stay at version 1. A backup always goes into a new or empty directory, so a partial one never replaces an older full one; keep that until you have a full backup again, after repairing the repository or dropping it with `reef repo forget`. A full disk, a destination that cannot be written or is moved away, or a failed database copy still stops the whole backup, and `reef restore` refuses what it left. A git directory outside the repository (from `jj git init --git-repo`, or for a second jj workspace of a colocated repository registered by itself), and objects borrowed through `objects/info/alternates`, are not copied, so the commits in them are not in the backup, which still exits 0: keep a copy of each. `reef backup` and `reef restore` name each path, the manifest lists them in the repository's `left_out`, and a restore needs them still there. So are `.git/config`, `.git/modules` and `.git/lfs` when they are links to somewhere else. A second workspace registered along with its main one is different: the backup holds the git directory with the main one, and names that entry in the second's `git_in` instead of `left_out`. Restore such a pair together, or move it by its main workspace (`--repo <main> --root <dir>`).

A repository on the Reef object backend has no git object store, so its backup copies the Reef cache instead: under the pause that reads the operation heads, the daemon flushes the cache, copies its `index.sqlite3` with SQLite's backup API, and then copies each pack the copied index lists up to the length the index covers. `reef restore` reads the copied `store/type` to know the backend and restores the cache with every object marked local only (`on_store` 0), so no local work is lost and nothing is evicted; a store remote's objects are fetched again. No user can create a Reef-backend repository yet; migration arrives in a later release.

## Reach the daemon from another machine

A daemon in a cloud VM, or on your desktop, can serve the CLI and the web UI to another machine over TLS with a token ([ADR 0049](adr/0049-remote-listener.md)). On the daemon's machine, start it with the remote listener and issue a token:

```sh
reef daemon start --serve-remote     # or [remote] enabled = true in config.toml
reef remote token create laptop --scope write
```

`token create` prints the token once, the key's fingerprint, and the line to run on the other machine, with the token on stdin so it never sits in your shell history:

```sh
reef remote add vm https://vm.example:7470 --fingerprint sha256:9f2c… --token-file - < token.txt
reef --remote vm ws list --repo <id>
reef --remote vm status --workspace <id>
```

Compare the fingerprint with `reef remote show` on the daemon's machine, over a channel you trust: that is what tells your client the daemon is the real one. The listener speaks only TLS; by default the daemon generates its own certificate and clients pin its key. `[remote] tls_cert` and `tls_key` use a certificate from a CA instead (a domain with an ACME client, or your VPN's certificate service), which needs no pin and is what a phone needs ([docs/phone.md](phone.md)). `[remote] listen` is `0.0.0.0:7470` by default and `[remote] names` the host name. A client gives each address of the name 30 s before it tries the next, and the TLS handshake 30 s.

- A token is `read` by default and expires in 30 days: `--scope write` lets it describe, abandon, undo, edit and create workspaces; `--expires never` keeps it until `reef remote token revoke`. `remote token list` shows when each was last used and from where; `rotate --overlap 1d` gives a new secret while the old one still works.
- In remote mode a command needs `--workspace` or `--repo`: this machine's directory is not on the daemon's. `here`, `ws run`, `ui`, `init`, `mcp`, `daemon` (except `status`), `config`, `backup`, `ws gc`, `store build`, `repo register`, `remote token` and `remote pair` run only on the daemon's machine.
- The web UI is at the URL `token create` prints (the link holds the token). With the generated certificate, the browser warns once; compare the fingerprint in its details before accepting.
- `reef remote pair iphone` puts the inbox, every proposal and its diff on your phone's Home Screen, with a token of its own; it decides with a passkey of its own: [docs/phone.md](phone.md).
- Until Reef has had an external security review, serve the listener on a private network (a VPN or a cloud VPC), not the open internet. A `read` token sees presence and workspace purposes, which carry agents' command lines.

## Configuration

`reef config show` prints the effective configuration and where each value came from. The settings you are most likely to change, in `config.toml` in the state directory:

```toml
[lease]
default = "30m"      # how long a workspace lives without a heartbeat
[workspace]
backend = "auto"     # apfs, overlayfs, fuse-overlayfs, reflink, or copy
[watcher]
backend = "auto"     # Watchman for repositories over 50,000 files when it is installed
[gc]
undo_window = "7d"   # snapshots and operations kept at least this long
interval = "1d"      # how often the daemon collects garbage by itself; "0s" turns it off
[build]
jobs = "auto"        # the machine's job count for every workspace's builds together
limit = true         # false: no jobserver, no job counts, no priority change
[disk]
floor = "auto"       # refuse new workspaces under this much free space: the larger of 20 GiB and 5%
```

Below `[disk] floor`, creates and store builds are refused with `DISK_SPACE_LOW` and a `next` that releases the idle workspace freeing the most; snapshots and releases never are ([docs/disk.md](disk.md)). The daemon collects garbage daily: old snapshots, unused bases, and unused stores. `reef ws gc` runs it now, and `--dry-run` reports what it would free.

## Known limitations in Phase 1

- Watcher snapshots are local: they stay in the repository on this machine and are never pushed or exported to git, until `reef publish` pushes a change.
- `reef publish` runs no git hook (run your checks first), and pushes with the daemon's environment and your git configuration: a daemon started from a shell without your SSH agent cannot use it ([docs/publishing.md](publishing.md#credentials-and-failures)).
- New workspaces start on `main`, `origin/HEAD`'s branch, `master` or `trunk` ([ADR 0022](adr/0022-shared-dependency-stores.md) decision 8 has the order). In a repository with none of these they start on the checkout's own working-copy change, and a `jj` command in the checkout rebases them; pass `--new-on <branch>`.
- In a git checkout, Reef imports branches but does not export: an agent's change is a jj change, not a git branch, until you make it one or publish it ([ADR 0024](adr/0024-repository-onboarding.md)).
- A workspace directory has neither `.git` nor `.jj`, so `git` and `jj` commands inside it fail: agents work on files, and you run `git` and `jj` in your checkout ([ADR 0014](adr/0014-workspace-model-on-jj.md)).
- `reef.toml` is read from the commit a workspace starts on, not from disk: commit it before it takes effect.
- A shared store is read-only, so a tool that writes a cache into it fails (Vitest's `node_modules/.vitest-cache`; Vite's `cacheDir` setting moves it), and so does an install that empties it: `npm ci` fails with `EACCES`. While the lockfile is unchanged the store already holds what it names, so skip the install. `reef ws create`, `reef ws run` and `reef here` name each mounted store; for a writable copy of a symlinked one, remove the link (`rm node_modules`) and install, both in one run under `reef ws run` (`reef ws run -- sh -c 'rm node_modules && npm ci'`). Install with the store's own `build` command, which runs from the workspace root, as `ws run` does; `reef ws run` prints it. A bind mount cannot be removed from inside the workspace. npm 11's `npm install` replaces the link with a directory of its own. A workspace with its own copy keeps it through a later `reef ws move`, which mounts the workspace's other stores; to get the store back, remove the copy and move again (`reef ws move <id> --change @`). On fuse-overlayfs a move starts the workspace on a new upper layer, which drops the copy, so the store comes back on its own.
- On macOS, and on Linux without `CAP_SYS_ADMIN`, a store is protected by file permissions only: a process running as the same user could make it writable again ([ADR 0022](adr/0022-shared-dependency-stores.md), [ADR 0016](adr/0016-overlayfs-privilege-tiers.md)).
- A workspace is not a sandbox. An agent runs as you and can do anything you can, in every workspace and through the daemon's socket; Reef isolates accidents and hostile repository content, not a hostile agent ([threat model](threat-model.md)).
- If your agents run in a harness sandbox, the sandbox does not know about Reef's socket: an agent that can reach it can create a workspace or a backup at any path you can write, and run a store build, outside the sandbox. Deny the socket (`<state>/daemon.sock`, and on Linux `$XDG_RUNTIME_DIR/reef/daemon.sock`) to keep it out, or set `[store] allow_builds = false` to let it use workspaces but never build ([threat model](threat-model.md#harness-sandboxes)).
- `reef store build` runs the command the repository's `reef.toml` declares, as your user, with `[store.env]` and network access. It prints the command first; `[store] allow_builds = false` in the daemon's `config.toml` turns builds off.
- Reef registers only repositories you own (their `.jj` or `.git`), as git's `safe.directory` does; `[repo] allow_foreign_owner = true` lifts that, for a daemon serving another user's checkout on purpose.
- Reef is built on jj-lib 0.47. A `jj` CLI from 0.46 or 0.47 works in a repository Reef uses; a newer `jj` may upgrade the repository's on-disk formats when you run it there ([ADR 0008](adr/0008-jj-lib-embedding-findings.md)).
- Tools that do not read `.git/info/exclude` see the `.jj/` directory.
- The remote listener's generated certificate is self-signed: browsers warn once per origin, and a phone's Home Screen app needs a certificate the phone trusts ([docs/phone.md](phone.md)). A restored state directory has a new key, so clients re-add the remote with its new fingerprint, and a backup older than a revocation brings the revoked token back: revoke it again after a restore.
- The binaries are not signed or notarized. Windows is not supported.

## Where next

- [The Python SDK](python-sdk.md): `pip install reef-vcs`, every API call from Python, and a workspace block for a program's own agents.
- [The TypeScript SDK](typescript-sdk.md): `npm install reef-vcs`, the same from Node.
- [The design](design.md): why Reef exists and where it is going.
- [Phases and tickets](dev-phases.md), the [architecture decisions](adr/README.md), [benchmarks](benchmarks.md), and [load tests](load-tests.md).
- Report a problem with the [issue template](https://github.com/reef-vcs/reef/issues/new/choose).
