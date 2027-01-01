# 0132. Writing a repository out as a bare git repository

- Status: accepted
- Date: 2027-01-01
- Ticket: R4.16

## Context

A team whose repository is on the Reef backend must be able to leave with git alone. [0131](0131-one-git-id-for-each-commit.md) fixes the git id of every commit. This record is about what writes them out: a directory that somebody else's `git` reads, that a later run adds to, and that a killed run must not break.

Two things in it are not free choices. git does not look for deltas between objects of one pack again, on a repack or a push, so a pack written without them stays many times too large and may be over what a host takes. And some of what git held is not in a Reef repository: the message and signature of an annotated tag, a tag of a file or a tree, and the order and modes of a few old trees.

## Decision

`reef_lib::jj::git_export` writes history through `GitObjectSink`, which takes one object at a time, and `export_to_dir` is its first user. The command, its API and its documentation are a later change.

### What is written

The commits that the heads reach and `have` does not, parents first. Of each commit's tree, only the entries that no parent holds at the same path **under the same git id**: everything else is there with the parent. The test is on git's ids, not Reef's, because a commit Reef wrote on an old tree holds the same Reef directory under another git id than its parent does, and needs its own tree written.

### The directory

- It is new (`create_dir`), empty, or holds `reef-export`, the marker of an earlier export. Any other is left as it is. Nothing in it is followed through a link, the directory itself included, and an `alternates` file is refused.
- `reef-export` records the git hash, each branch and tag with the git id and the Reef commit it was written as, and, before they change, what they are about to be. `reef-export.lock` lets one run at a time write.
- The order of a run is: the pack and its index under temporary names, synced; the marker with what is pending; the names; the read-back; every ref by one rename of `packed-refs`; the marker. The next run after a stopped one keeps the pending refs if any of them is there, and removes the pack if none is.
- A branch or tag that is not as the marker records it was changed by somebody else, and the run refuses it by name before it writes. A branch moves only forward. A tag does not move.
- Success means read back: the repository is opened afresh, every object the run wrote is hashed, and everything every ref reaches is found.

### What only the migrated git repository holds

It is taken from `originals`, the git repository the migration left, when it is there.

- An annotated tag of a commit that kept its id is copied byte for byte, its tag objects and all. Otherwise the tag is a plain one, and the result names it. Without `originals` every plain tag is named, since nothing says which were annotated.
- A tag of a file or a tree is copied with what it reaches, and one that cannot be read whole is named as missing. Without `originals` such a tag is not known of.
- An old tree that the rule of 0131 cannot write is taken raw, from `originals` or from the export itself. It is taken only when its bytes hash to the id the commit's origin names **and** converting them gives the Reef tree, subtree by subtree. A commit whose origin lies fails the second. Where no repository holds such a tree, the commit is refused, with the directory or the directories among which it is.

### The pack

Reef writes the pack and its version 2 index itself. A blob or tree is written as an `OFS_DELTA` against the last version written of the same path, when the delta is under half its size. Objects over 16 MiB are streamed whole and are never a base, at most 128 MiB of last versions are kept, the oldest dropped first, and a chain stops at git's own depth of 50. A pack needs no object outside itself.

The two limits were chosen on [gitoxide](https://github.com/GitoxideLabs/gitoxide)'s history, 18,504 commits and 227,591 objects, where the pack came out at 93 MB. With 32 MiB of last versions it was 38% larger, and with 512 MiB 1.5% smaller. With a 1 MiB object limit it was 49% larger; with 64 MiB it was 10% smaller, and the process's peak memory about 280 MB higher.

## Consequences

- The result is an ordinary bare repository. `git clone` and `git push` work on it with no Reef.
- Each run adds a pack. git's own `gc` may combine them.
- A repository whose history holds an old tree in another order or mode can be exported with its ids only where the migrated git repository, or an earlier export of it, is still at hand. Writing such history with new ids is not built.
- The delta encoder matches 16-byte blocks of one base and nothing cleverer, so a pack is larger than git's after its own repack.
- A later sink, for the pack stream of a push, gets the same objects and bases.

## Alternatives considered

- **Let `git` index or repack the result.** It needs a `git` program, which [R4.14](../dev-phases.md) removes the need for, and a repack of an undeltified pack costs the memory and time the deltas save.
- **Write loose refs.** A run stopped part way would leave some branches new and some old.
- **Judge a directory by what it looks like.** A guess about somebody's repository. A marker decides.
- **Take a raw tree on its hash alone.** A commit can carry the origin of a public one with other content, and the export would then show the public history under a Reef commit that says something else.
