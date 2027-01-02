# Migrating a repository to Reef's format

Experimental until R4.16: a repository in Reef's own format cannot publish or fetch with git yet, and no command migrates one yet. What exists is the check.

```sh
reef repo migrate --check            # the repository you are in
reef repo migrate --check <REPO>     # an id, id prefix, or path
```

A repository in Reef's format can be written out to plain git again with `reef repo export` ([leaving.md](leaving.md)).

It converts the whole repository into a staging directory, `.jj/repo.migrating`, reads the result back, removes the directory, and says what it found. It changes nothing else: it moves no ref, writes no operation, and imports nothing from git. It is an administrator's call, so it does not run against a remote daemon (`--remote`).

## What it reports

`ready` says whether anything would stop a migration. The command exits 0 either way, so a script reads `ready`. Each entry of `blockers` has a `reason`, a `message`, and, where there is a command to run, `next`, a `reef` or `git` command.

| Reason | What stands in the way |
| --- | --- |
| `WORKSPACES_ACTIVE` | A Reef workspace is active. Release it. |
| `MIGRATION_BUSY` | A change is in the landing queue, or a job is queued or running. |
| `GIT_REFS_NOT_IMPORTED` | Git has a branch, tag or `HEAD` that jj has not imported, so its history was not checked. See below. |
| `GIT_REMOTES` | The repository has a git remote. A migration will need `--force`, since the result cannot publish to it or fetch from it until R4.14 to R4.16. |
| `LOW_DISK_SPACE` | Too little free space to convert. |
| `UNKNOWN_REEF_WORKSPACE` | jj's view names a Reef workspace this daemon never made. |
| `NETWORK_VOLUME`, `OTHER_VOLUME` | `.jj` is on a network volume, or `.jj/repo` is on another volume than `.jj`. |
| `WORKSPACE_UNREADABLE`, `WORKSPACE_BUSY` | A jj workspace cannot be found or read, or its recorded directory now belongs to something else, or a `jj` command holds it. |
| `MIGRATION_SOURCE_…` | The converter refuses the source: a shallow or partial clone, a missing, corrupt or replaced object, something Reef's format cannot hold, or a layout it does not read. |
| `STAGING_LEFTOVER` | An earlier run's staging directory cannot be removed. |

The converter stops at its first refusal, so there may be more behind it.

### Refs and `HEAD`s not imported

`unimported_git_refs` lists them. The check imports nothing.

- Branches, tags, and the main workspace's `HEAD`: `reef repo register`, run again, imports them. Unlike `jj`, it does not snapshot the working copy first, so it never hides a commit a workspace's working copy is on or builds on. The first registration of a jj repository imports nothing.
- Another jj workspace's `HEAD`: only `jj` imports it. Run `jj -R <workspace> git import`.
- A git worktree that is no jj workspace, with a detached `HEAD` that no branch reaches: `next` makes a branch of the commit and imports it.

### What is left in git

`fully_checked` is true when the whole repository was converted, and every branch, tag and `HEAD` git holds was read. It does not cover what `git_only_refs` lists (below), such as a stash. `losses`, present when it was converted, lists what a migration would not carry over whole: conflicted commits and trees whose old git ids will not resolve, annotated tags' messages and signatures, git notes, Git LFS content, and unknown entries of `.jj/repo`. Each list holds its first 100 entries, beside a count of all of them.

`git_only_refs` lists what jj never imports and the migrated repository would not have: `refs/stash`, refs outside branches and tags such as `refs/pull/`, and a branch whose name is not UTF-8. They stay in the git repository. So do the commits of an operation in progress (`MERGE_HEAD`, `ORIG_HEAD` and the like) and the refs a linked git worktree keeps for itself, which are not listed. Reflogs are not read, so older stashes are not listed either.

The commits whose old ids will not resolve are the ones Reef cannot rebuild exactly as git has them. An export of history that includes them to a new git host, which Reef cannot do yet, would refuse them.

### Commits too wide for a Reef store server

A [Reef store server](store-protocol.md), which is optional, takes a commit of at most 1,024 parents and 2,047 trees (a conflicted commit has one tree for each side and base). Git allows more, and so does Reef's format. The check names such commits in `warnings`, by their git ids: the first five and how many more. It stops no migration, and the repository works without a store, but neither these commits nor any commit built on them can be pushed to one.

## Disk and time

The check needs room for the converted copy while it runs. It does not convert with less free space than the smaller of two estimates, warns below the larger, and stops at Reef's disk floor ([disk.md](disk.md)). It takes about as long as a migration would: minutes on a large repository, and longer with a long operation log. Progress goes to stderr.

## While it runs

- Only one check of a repository runs at a time, and no GC or backup runs beside it.
- `jj` commands in your own workspaces of the repository wait, since the check holds their working-copy locks. On a registered repository, so does `reef repo register` when git's `HEAD` moved: it says so and exits 6.
- On a registered repository, `reef repo register` takes the lock `jj` takes while it syncs with git. While a `jj` command holds it for more than two seconds, it says so and exits 6. A first registration does not fail for it.
- Interrupting the command stops the check, which removes its staging directory. If the daemon is killed, the directory stays until the next check removes it.
- Unplugging the repository's disk fails the check. It can still end the daemon: git's pack files are read through memory maps, by the check and by the daemon's other work on the repository, and reading a map of a file that is gone is fatal. The next command starts the daemon again, and the next check removes what was left.
