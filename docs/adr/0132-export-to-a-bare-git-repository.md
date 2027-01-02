# 0132. Writing a repository out as a bare git repository

- Status: accepted
- Date: 2027-01-01
- Ticket: R4.16

## Context

A team whose repository is on the Reef backend must be able to leave with git alone. [0131](0131-one-git-id-for-each-commit.md) fixes the git id of every commit. This record is about what writes them out: a directory that somebody else's `git` reads and may then use, by cloning it, pushing to it and collecting its garbage.

Two things in it are not free choices. git does not look for deltas between objects of one pack again, on a repack or a push, so a pack written without them stays many times too large and may be over what a host takes. And some of what git held is not in a Reef repository: the message and signature of an annotated tag, a tag of a file or a tree, refs that are neither branches nor tags, and the order and modes of a few old trees.

## Decision

`reef_lib::jj::git_export` writes history through `GitObjectSink`, which takes one object at a time, and `export_to_dir` is its first user. The command, its API and its documentation are a later change.

### An export makes a whole new repository

The target does not exist. Anything that is there is refused, an earlier export and an empty directory included. Nothing that another made is replaced or removed, and nothing is ever added to a repository that somebody may be using.

Writing again into an export would have to guess what is still wanted there. A branch, a `HEAD` of a worktree, a reflog or a push that arrives while the run writes can each keep objects or refs, and a run that removes what it takes to be its own leftovers, or writes the refs it read a minute ago, loses them. git already has the rules for this. Whoever has an older export, or a host, to bring up to date exports to a new directory and runs `git push` from it, and git refuses what would lose another's work.

### How a run writes

- It writes in a directory of its own beside the target, so on the same disk, named `reef-export-unfinished-<process>-<n>`. The repository is written in `repository/` inside it, which nobody else knows of, so `HEAD`, the refs and the pack are written once and no lock of git's is taken.
- It reads the repository back there and syncs it. Then it claims the target with `mkdir`, which fails when anything is there, renames the repository over the empty directory it made, and syncs the parent. This works on every file system. Of two runs to one target, one claims it and the other is refused. A run that is killed between the two steps leaves an empty directory at the target, which the next run refuses by name.
- A run removes its own directory when it ends, and nothing else. Anything beside the target whose name begins with `reef-export-unfinished` is named in the result and left: it may be what a killed run left, or what another export, on this machine or another, is writing now. The note in it says to delete it when no export is.

### Reading back

`HEAD`, `config` and `packed-refs` are held against the bytes that were written, since the ids that are looked for next come from memory and not from them. The repository is opened afresh. The pack's header count and checksum are held against the file, the index against the bytes its objects give, every object is hashed, and everything every ref reaches is looked for **in the pack**: gitoxide, like git, answers for the empty tree whether or not a repository holds it, and `git fsck` wants it there.

### What is written

The commits that the heads reach and `have` does not, parents first. Of each commit's tree, only the entries that no parent holds at the same path **under the same git id**: everything else is there with the parent. The test is on git's ids, not Reef's, because a commit Reef wrote on an old tree holds the same Reef directory under another git id than its parent does. A parent's submodule holds nothing, whatever id it names. An export gives no `have`; a push does.

### What only the migrated git repository holds

It is taken from `originals`, the git repository the migration left, when it is there.

- An annotated tag of a commit that kept its id is copied byte for byte, its tag objects and all. Otherwise the tag is a plain one and the result names it, unless `originals` holds a ref of its name that is a commit, which proves it was plain. So without `originals` every plain tag is named.
- A tag of a file or a tree is copied with what it reaches.
- An old tree that the rule of 0131 cannot write is taken raw. It is taken only when its bytes hash to the id the commit's origin names **and** converting them gives the Reef tree, subtree by subtree. A commit whose origin lies fails the second. Without such a tree the commit is refused, with the directory or the directories among which it is.
- Every ref of `originals` that the export does not have is named with why, and so is every branch and tag of the repository: a branch not asked for, one that only the repository has, a tag outside the history, one the repository has no tag for, a symbolic one, one that cannot be read whole, a name that is not UTF-8, and notes, a stash and other namespaces. The refs jj keeps commits by are one line with their count.

### The pack

Reef writes the pack and its version 2 index itself. A blob or tree is written as an `OFS_DELTA` against the last version written of the same path, when the delta is under half its size. Objects over 16 MiB are streamed whole and are never a base. The last versions of trees and files are kept as bases while their contents are at most 128 MiB together, the oldest dropped first, and a chain stops at git's own depth of 50. A pack holds an object once and needs no object outside itself.

The two limits were chosen on [gitoxide](https://github.com/GitoxideLabs/gitoxide)'s history, 18,504 commits and 227,591 objects, where the pack came out at 93 MB. With 32 MiB of last versions it was 38% larger, and with 512 MiB 1.5% smaller. With a 1 MiB object limit it was 49% larger; with 64 MiB it was 10% smaller, and the process's peak memory about 280 MB higher.

### Memory

A run keeps a few entries in memory for every object: its ids, that it was written, its place in the pack, and in the read-back that it was reached. None of this is spilled to disk. The ids only save time, so when they cannot be saved, as with a locked index, the run says so in the log once, keeps them to itself and goes on. Review measured 0.4 to 0.6 KB of heap for each object while writing; the ids are now saved 20,000 at a time, dropped before the read-back, and a base takes no more than its contents, which together took about a quarter off the peak on a history of 506,000 objects.

A history of 10 million objects would need about 3 to 6 GB of heap. This is an estimate from those runs, not a measurement, and it is accepted for now.

## Consequences

- The result is an ordinary bare repository. `git clone` and `git push` work on it with no Reef.
- Each export writes the whole history, and needs the room for it beside the target.
- A repository whose history holds an old tree in another order or mode can be exported with its ids only where the migrated git repository is still at hand. Writing such history with new ids is not built.
- The directory of a killed run takes the room of what it had written until somebody deletes it.
- The delta encoder matches 16-byte blocks of one base and nothing cleverer.
- A later sink, for the pack stream of a push, gets the same objects and bases.

## Alternatives considered

- **Add to an earlier export: only what is new, refs forward only.** It needs a record of what was written, a way to finish or undo a stopped run, and git's locks. Review found two ways it lost history somebody had pushed into the directory, and `git push` does the same job with git's own protection.
- **Let `git` index or repack the result.** It needs a `git` program, which [R4.14](../dev-phases.md) removes the need for, and a repack of an undeltified pack costs the memory and time the deltas save.
- **Write straight into the target.** A killed run would leave part of a repository there.
- **Accept an empty directory and rename over it.** It is replaced, not filled: its mode, its owner and its access lists go, and a private history can come out readable by everybody on the machine.
- **Remove what an ended run left, under a lock that a live run holds.** Such a lock on a directory does not hold between the machines of a network file system, and what was checked can be exchanged before it is removed.
- **Take a raw tree on its hash alone.** A commit can carry the origin of a public one with other content, and the export would then show the public history under a Reef commit that says something else.

## Amendment, 2027-01-01 (R4.16 PR 3b): the command

`reef repo export` calls `MaintenanceService.ExportRepository`: ADMIN, on the local socket only, a server stream. It holds the daemon's maintenance lock and loads the head on the repository's thread; the walk runs off it, so the repository's other work goes on.

**Which branches go.** `trunk()`, every landing destination, every bookmark whose commit is on a git remote, and each one the caller names. The remote of a Reef store is not a git remote, since what is only there may be a draft.

**What is history.** The commits of `trunk()`, of the destinations and of the git remotes' branches and tags, with all they reach. The rest of an export has not landed, and [0131](0131-one-git-id-for-each-commit.md) asks the landing gate's question of it first: its names and paths (`check_brought`) and its fields, whatever its origin says.

**Lists are sent in parts.** A repository can have more refs than one message holds, so the lists of what was written and left out come in `listing` messages of about 1 MiB before the summary.
