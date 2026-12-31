# Migrating a repository to Reef's format

Experimental until R4.16: a repository in Reef's own format cannot publish or fetch with git yet, and no command migrates one yet. What exists is the check.

```sh
reef repo migrate --check            # the repository you are in
reef repo migrate --check <REPO>     # an id, id prefix, or path
```

It converts the whole repository into a staging directory, `.jj/repo.migrating`, reads the result back, removes the directory, and says what it found. It changes nothing else: it moves no ref, writes no operation, and imports nothing from git. It is an administrator's call, so it does not run against a remote daemon (`--remote`).

## What it reports

`ready` says whether anything would stop a migration. The command exits 0 either way. Each entry of `blockers` has a `reason`, a `message`, and, where there is a command to run, `next`.

| Reason | What stands in the way |
| --- | --- |
| `WORKSPACES_ACTIVE` | A Reef workspace is active. Release it. |
| `MIGRATION_BUSY` | A change is in the landing queue, or a job is queued or running. |
| `GIT_REMOTES` | The repository has a git remote. A migration will need `--force`, since the result cannot publish to it or fetch from it until R4.14 to R4.16. |
| `LOW_DISK_SPACE` | Too little free space to convert. |
| `UNKNOWN_REEF_WORKSPACE` | jj's view names a Reef workspace this daemon never made. |
| `NETWORK_VOLUME`, `OTHER_VOLUME` | `.jj` is on a network volume, or `.jj/repo` is on another volume than `.jj`. |
| `WORKSPACE_UNREADABLE`, `WORKSPACE_BUSY` | A jj workspace cannot be found or read, or a `jj` command holds it. |
| `MIGRATION_SOURCE_…` | The converter refuses the source: a shallow or partial clone, a missing, corrupt or replaced object, something Reef's format cannot hold, or a layout it does not read. |
| `STAGING_LEFTOVER` | An earlier run's staging directory cannot be removed. |

The converter stops at its first refusal, so there may be more behind it.

`losses`, present when the whole repository was converted (`converted`), lists what a migration would not carry over whole: conflicted commits and trees whose old git ids will not resolve, annotated tags' messages and signatures, git notes, Git LFS content, and unknown entries of `.jj/repo`. Each list holds its first 100 entries, beside a count of all of them.

The commits whose old ids will not resolve are the ones Reef cannot rebuild exactly as git has them. An export of history that includes them to a new git host, which Reef cannot do yet, would refuse them.

`unimported_git_refs` lists git refs, and `HEAD`, that jj has not imported. What only they reach was not checked. Run `jj git import`, then check again.

## Disk and time

The check needs room for the converted copy while it runs. It does not convert with less free space than the smaller of two estimates, warns below the larger, and stops at Reef's disk floor ([disk.md](disk.md)). It takes about as long as a migration would: minutes on a large repository, and longer with a long operation log. Progress goes to stderr.

## While it runs

- Only one check of a repository runs at a time, and no GC or backup runs beside it.
- `jj` commands in your own workspaces of the repository wait, since the check holds their working-copy locks.
- Interrupting the command stops the check, which removes its staging directory. If the daemon is killed, the directory stays until the next check removes it.
