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

The target does not exist, or is an empty directory. Anything else is refused, an earlier export included. Nothing is ever added to a repository that somebody may be using.

Writing again into an export would have to guess what is still wanted there. A branch, a `HEAD` of a worktree, a reflog or a push that arrives while the run writes can each keep objects or refs, and a run that removes what it takes to be its own leftovers, or writes the refs it read a minute ago, loses them. git already has the rules for this. Whoever has an older export, or a host, to bring up to date exports to a new directory and runs `git push` from it, and git refuses what would lose another's work.

### How a run writes

- It writes in a directory of its own beside the target, so on the same disk, named `reef-export-unfinished-<process>-<n>`. The repository is written in `repository/` inside it, which nobody else knows of, so `HEAD`, the refs and the pack are written once and no lock of git's is taken.
- It reads the repository back there, syncs it, renames it to the target in one step and syncs the parent. So a target that is there is a whole repository, and a killed or refused run leaves the target as it was. Of two runs to one target, one rename wins and the other is refused.
- A run holds a lock on its directory. The next export beside it removes a directory that an ended run left only when it is provably one: the name, the marker file in it, nothing else in it but the repository, and a free lock. Any other of the name is left and named in the result.

### Reading back

The repository is opened afresh. The pack's header count and checksum are held against the file, the index against the bytes its objects give, every object is hashed, and everything every ref reaches is looked for **in the pack**: gitoxide, like git, answers for the empty tree whether or not a repository holds it, and `git fsck` wants it there.

### What is written

The commits that the heads reach and `have` does not, parents first. Of each commit's tree, only the entries that no parent holds at the same path **under the same git id**: everything else is there with the parent. The test is on git's ids, not Reef's, because a commit Reef wrote on an old tree holds the same Reef directory under another git id than its parent does. A parent's submodule holds nothing, whatever id it names. An export gives no `have`; a push does.

### What only the migrated git repository holds

It is taken from `originals`, the git repository the migration left, when it is there.

- An annotated tag of a commit that kept its id is copied byte for byte, its tag objects and all. Otherwise the tag is a plain one and the result names it, unless `originals` holds a ref of its name that is a commit, which proves it was plain. So without `originals` every plain tag is named.
- A tag of a file or a tree is copied with what it reaches.
- An old tree that the rule of 0131 cannot write is taken raw. It is taken only when its bytes hash to the id the commit's origin names **and** converting them gives the Reef tree, subtree by subtree. A commit whose origin lies fails the second. Without such a tree the commit is refused, with the directory or the directories among which it is.
- Every ref of `originals` that the export does not have is named with why: a branch not asked for, a tag outside the history, one the repository has no tag for, a symbolic one, one that cannot be read whole, a name that is not UTF-8, and notes, a stash and other namespaces. The refs jj keeps commits by are one line with their count.

### The pack

Reef writes the pack and its version 2 index itself. A blob or tree is written as an `OFS_DELTA` against the last version written of the same path, when the delta is under half its size. Objects over 16 MiB are streamed whole and are never a base. The last versions of trees and files are kept as bases while their contents are at most 128 MiB together, the oldest dropped first, and a chain stops at git's own depth of 50. A pack holds an object once and needs no object outside itself.

The two limits were chosen on [gitoxide](https://github.com/GitoxideLabs/gitoxide)'s history, 18,504 commits and 227,591 objects, where the pack came out at 93 MB. With 32 MiB of last versions it was 38% larger, and with 512 MiB 1.5% smaller. With a 1 MiB object limit it was 49% larger; with 64 MiB it was 10% smaller, and the process's peak memory about 280 MB higher.

### Memory

A run keeps a few entries in memory for every object: its ids, that it was written, its place in the pack, and in the read-back that it was reached. None of this is spilled to disk. Review measured 0.4 to 0.6 KB of heap for each object while writing; the ids are now saved 20,000 at a time, dropped before the read-back, and a base takes no more than its contents, which together took about a quarter off the peak on a history of 506,000 objects.

A history of 10 million objects would need about 3 to 6 GB of heap. This is an estimate from those runs, not a measurement, and it is accepted for now.

## Consequences

- The result is an ordinary bare repository. `git clone` and `git push` work on it with no Reef.
- Each export writes the whole history, and needs the room for it beside the target.
- The target may be an empty directory that a process stands in; the rename replaces it, and that process then stands in a removed directory.
- A repository whose history holds an old tree in another order or mode can be exported with its ids only where the migrated git repository is still at hand. Writing such history with new ids is not built.
- A directory of an ended run stays until another export is made in the same parent.
- The delta encoder matches 16-byte blocks of one base and nothing cleverer.
- A later sink, for the pack stream of a push, gets the same objects and bases.

## Alternatives considered

- **Add to an earlier export: only what is new, refs forward only.** It needs a record of what was written, a way to finish or undo a stopped run, and git's locks. Review found two ways it lost history somebody had pushed into the directory, and `git push` does the same job with git's own protection.
- **Let `git` index or repack the result.** It needs a `git` program, which [R4.14](../dev-phases.md) removes the need for, and a repack of an undeltified pack costs the memory and time the deltas save.
- **Write straight into the target.** A killed run would leave part of a repository there.
- **Take a raw tree on its hash alone.** A commit can carry the origin of a public one with other content, and the export would then show the public history under a Reef commit that says something else.
