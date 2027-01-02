# Rebasing and fetching

`reef rebase` brings a workspace's change onto the newest trunk: it fetches trunk's branch from the repository's git remote, moves the change (with every change below it that trunk lacks, and every change above it) onto trunk's head, and updates the files in every workspace it moved. No jj is needed at the root, and nothing runs in the root checkout. [ADR 0071](adr/0071-rebasing-and-following-trunk.md) records the decisions; this page is how to use it.

```sh
reef rebase                         # from inside a workspace: fetch, then rebase onto trunk
reef rebase --onto main@origin      # a destination of your choice (also -d, --destination)
reef rebase --source                # only this change and those above it
reef rebase --no-fetch              # onto the trunk Reef last saw (it snapshots first, always)
reef fetch                          # fetch trunk's branch alone; --branch, --git-remote
```

The MCP server's `rebase_change` tool and the SDKs' `workspace.rebase()` do the same.

## What moves

| Mode | Moves | Like |
| --- | --- | --- |
| branch (default) | every commit of the change's ancestry the destination lacks, from its roots, with all their descendants | `git rebase main` on a branch, `jj rebase -b @ -d main` |
| `--source` (`-s`) | the change's commit and its descendants | `jj rebase -s @ -d main` |

Change ids stay; commit ids change. Every workspace on a moved commit is snapshotted first, and afterwards checks out its new tree; edits it made in between are carried onto the new commit ([ADR 0039](adr/0039-carrying-edits-through-a-write.md)). Bookmarks on moved commits move with them.

**What it costs on disk.** Each moved workspace's directory is updated by jj's tree-diff check-out: only files that differ between its old and new trees are written or removed. A rebase over a trunk that changed 100 files of 4 KiB grows a workspace by about 400 KiB, on any backend ([benchmarks](benchmarks.md#rebasing-259)).

## The destination

Without `--onto`, the destination is `trunk()` after the fetch, or its remote-tracking bookmark when that is ahead of a local one: a git user's local `main` is rarely fast-forwarded, and Reef never moves it to get there. The answer's `onto` says which (`main`, or `main@origin` with a note that the local bookmark was left behind).

## The fetch

By default a rebase first fetches the destination's branch (trunk's, or the bookmark `--onto` names; a commit or a revset fetches nothing) in an operation of its own, of kind `fetch`. The daemon runs the user's git with the daemon's environment, every prompt disabled, as a publish does ([publishing](publishing.md#credentials-and-failures)), never on the repository's thread, under the same guard ([publishing](publishing.md#how-long-git-may-run-and-how-much-memory)), which ends git at `[fetch] timeout` (default 2 minutes). A dropped connection is tried once more. It fetches named branches only: no tags, no other branches.

- The remote-tracking bookmark (`main@origin`) moves to what the remote has.
- A tracked local bookmark of the same name is fast-forwarded, **except git's checked-out branch** in a colocated repository: a person's checkout is never moved under them; the note says so, and the rebase targets the remote bookmark.
- A landing destination whose policy pushes it (`[landing] push`, R3.17) is only ever fast-forwarded by a fetch, tracked or not: when it and the remote have diverged, or the remote changes a policy file, it is left where it is and a note says so, rather than merged into a conflict that would stop its landings ([landing](landing.md#pushing-landed-history)).
- A branch the remote does not have is reported `missing` and left as it is. Run `jj git fetch` to forget a branch deleted on the host.
- A fetch is not undoable: it records what the remote has. Fetch again instead.

**A failed fetch fails the rebase**, with its reason (`GIT_AUTH_FAILED`, `GIT_UNREACHABLE`, `GIT_FETCH_FAILED`, `FETCH_TIMEOUT`, `FETCH_IN_PROGRESS`, `FETCH_DISABLED`, and [without git](#without-a-git-program) `GIT_SETTING_UNSUPPORTED`, `GIT_REQUIRED`, `SSH_NOT_FOUND`) and `next` the same command with `--no-fetch`, which rebases onto the trunk Reef last saw. A repository with no git remote rebases without fetching and says so. `[fetch] enabled = false` in the daemon's config refuses every fetch.

Through the remote listener a rebase never fetches (the note says so), and `reef fetch` is refused: a remote token never reaches the user's git credentials.

### Without a git program

Where git is installed, Reef uses it, and nothing below applies. Where the daemon finds no `git` on its `PATH`, it fetches with its own code, over HTTPS (and plain HTTP) and SSH, and `reef here` says so. macOS's `/usr/bin/git` counts only once the developer tools behind it are installed. A git named in `[gc] git_executable` is never replaced: when it is missing, the fetch fails with `GIT_NOT_FOUND`. Publishing and landing pushes still need git.

It moves the same refs to the same commits, under the same guard, limits, reasons and texts. No ref moves unless every object it reaches is here, counting what a ref already reaches as complete, as git does. A pack is taken into a directory of the fetch's own (`reef-incoming-…`, beside `objects`) and moved in once it is checked, and what an ended fetch left there is removed by the next. The process that fetches is the one a timeout, the memory limit or a cancel ends, and it moves no ref: the daemon moves them after it has answered, so ending a fetch leaves no lock of git's behind. A daemon that is told to stop moves them first; one that is killed leaves the objects, and the next fetch moves the refs. A small fetch that is ended while it writes can leave loose objects that no ref names; the next fetch asks for whatever is missing under them. A pack and its index are synced to disk before a ref names them. SSH goes through your `ssh` program, as git's does, so its configuration, agents, keys and jump hosts keep working; without one, the fetch fails with `SSH_NOT_FOUND`.

It follows these, from the system's, your and the repository's git configuration and the daemon's environment:

- `remote.<name>.url`, `url.<base>.insteadOf`, `protocol.allow`, `protocol.<name>.allow`, `protocol.version`, `GIT_ALLOW_PROTOCOL`, also for where a redirect leads
- `fetch.unpackLimit`, `transfer.unpackLimit`
- `core.fsync` and `core.fsyncObjectFiles`, for loose objects; a pack and its index are always synced, and refs never are
- `http.extraHeader`, `http.userAgent`, `http.followRedirects`, `http.sslCAInfo`, also scoped to a URL (`http.<url>.*`), and `GIT_SSL_CAINFO`, `GIT_HTTP_USER_AGENT`
- `credential.helper`, `credential.username`, `credential.useHttpPath`, also scoped to a URL; every matching entry counts, in the order written
- `core.sshCommand`, `ssh.variant`, `GIT_SSH`, `GIT_SSH_COMMAND`, `GIT_SSH_VARIANT`
- `http.proxy` or `remote.<name>.proxy` set empty, and `no_proxy`, which turn a proxy off

A password in the remote's URL is sent only when the server asks for one, and only to the URL's own scheme, host and port.

A credential helper that starts with `!` or is a path runs through the shell, as git runs it. A named one (`helper = store`) runs `git-credential-<name>` from the daemon's `PATH`; `store`, `cache` and the macOS keychain's come with git, so they are refused when a remote asks for credentials. A helper's standard error is dropped.

**A setting it cannot follow stops the fetch**, with `GIT_SETTING_UNSUPPORTED` and the setting's name, before anything is sent. It is never ignored. A redirect is checked again for the URL it leads to, and is not followed where one applies there. Only a password program or a missing credential helper is named later, when a remote asks for a password. That is every setting under `http.*`, `credential.*`, `remote.<name>.*` (of the remote fetched), `url.*`, `ssh.*`, `protocol.*` or `transfer.*` that applies and is not listed above or known to change nothing about a fetch: proxies, client certificates, `http.sslVerify = false`, cookie files, `transfer.fsckObjects`, a `core.sharedRepository` that shares, and the rest. So are a proxy variable that applies (`https_proxy`, `ALL_PROXY`, …), `GIT_SSL_NO_VERIFY` and git's other TLS variables, `GIT_ASKPASS`, `core.askPass` or `SSH_ASKPASS` when a password is needed, a `~/.netrc` entry for the host, `GIT_CONFIG_PARAMETERS`, and an `includeIf` condition other than `gitdir` and `onbranch`. `http.*` and `credential.*` do not apply to an SSH remote.

**Nothing tidies the repository without git.** A fetch of fewer objects than `fetch.unpackLimit` (100 by default) writes each as a file of its own, and a larger one keeps the server's pack, as git does. git merges and prunes these in `git gc`. Without git nothing does, and jj's snapshots add such files too. Fetching goes on working: the daemon opens the repository again when it holds more packs than before. What grows is the disk they take and the time to find an object. When either matters, install git (on macOS, the developer tools) and run `git gc` in the repository. Do it before `.git/objects/pack` holds 30,000 packs: gitoxide, which Reef and jj read with, opens no more than 32,767.

Four things only git does, and are refused with `GIT_REQUIRED` and `needs`: a `shallow` repository, a `partial` clone, a remote that is a path on this machine (`local_remote`), and `git://` or a remote helper (`protocol`).

### A repository that lost objects

A power cut, a full disk or a removed file can leave a ref that names a commit the repository no longer has, or an empty pack. Reef's own code then fails with `GIT_FETCH_FAILED`, and the hint says what is gone is to be mended with git. Install git (on macOS, the developer tools) on that machine, or copy the repository to one that has it, and in the repository's git directory (`.git`, or the path the hint names):

1. Remove the files that have nothing in them, and the index over all packs: `find .git/objects -type f \( -size 0 -o -name multi-pack-index \) -delete`.
2. Fetch everything again: `git --git-dir .git fetch --refetch origin`.
3. If git answers `bad object <ref>`, the remote no longer has what that ref names. Remove the ref with `git --git-dir .git update-ref -d '<ref>'` and go back to step 2.

What only this repository had, such as commits never pushed, cannot be brought back this way. Restore those from a backup.

## Conflicts

A rebase whose result conflicts is written and succeeds (exit 0). The conflicted files carry jj's markers on disk, and the answer lists each change that introduces a conflict, with its first paths, and `next` is `reef conflict show -r <change>`. The conflict is assigned to the session that owns the change ([conflicts](conflicts.md)). Resolve the files; the next snapshot records the resolution. `reef undo <operation>` returns everything to before the rebase.

## Proposals

A rebase records no lifecycle transition. A proposed change it moves reads `amended`: the reviewers' view and the evidence were for the old tree, so propose it again (`reef propose`, which is the answer's `next`) once the rebased tree is ready. A queued change is refused (`CHANGE_QUEUED`): the landing service lands exactly the queued commit and rebases it itself.

## Refusals

| Reason | Why | What to do |
| --- | --- | --- |
| `INCLUDES_WORKING_COPY` | another workspace's change is below this one, and branch mode would move it under that agent | `next`: rebase that workspace, which moves both; or `--source` |
| `IMMUTABLE_REVISION` | a commit to move is already on trunk or under a tag | rebase a change above it; start new work with `reef ws move <id> --new-on main` |
| `CHANGE_DIVERGENT` | a change to move has two visible commits | abandon the one you do not want |
| `CHANGE_QUEUED` | a change to move is queued to land | wait for it, or withdraw it first |
| `CONFLICT_ANCESTORS` | the destination brings unresolved conflicts and the change would rest on more than the policy allows ([conflicts](conflicts.md#building-on-conflicts), R3.30) | resolve them first (`next` lists them), rebase onto another destination, or `--source` |
| `REBASE_ONTO_DESCENDANT` | the destination is one of the moved commits or above one | choose a destination outside the stack |
| `RANGE_TOO_LARGE` | more than 1,000 commits would move | `--source`, or a smaller set |
| `NO_DESTINATION` | no `--onto` and no `trunk()` | name the destination |

Already on the destination's head, a rebase records nothing (`up_to_date`) and exits 0. A change whose edits the destination already has (after a host's squash merge) is kept, reported empty, with a note: abandon it with `reef abandon`, or keep working in it.

## A workspace whose change has landed

When a workspace's change reaches `trunk()`, or `main@origin` when that is ahead of your local `main` (landed by Reef, merged on the host and fetched, or a bookmark moved by hand), the daemon gives the workspace a new empty change on top of it, so its next edit is a new change rather than an amendment of what landed ([#248](https://github.com/reef-vcs/reef/issues/248)). For a proposed change this happens in the operation that records the landing. Until the daemon acts, and for a commit under a tag, a snapshot never rewrites a landed commit: it starts the new change itself, and its operation's description says so. `reef rebase` on a workspace whose change has landed starts the new change on the destination. A commit on another landing destination (a bookmark something landed on, or is queued to land on) is treated the same way, and no rebase moves it (#479).

## `reef here`

`reef here` shows how far the workspace's change is behind trunk (`behind_trunk`, as of Reef's last fetch or ref import) and suggests `reef rebase` when it is.
