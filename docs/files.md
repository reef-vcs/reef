# Browsing files

The web UI's **Files** tab reads a revision's tree, one file at a time, at the
operation the header scrubber names, and searches the tree's symbols. It is
at `/repos/<id>/files`, on a computer; a link to it works on a phone too. The
same tree as a surface, with every active workspace's change and the live heat
over it, is the [map](map.md).

## The page

| Parameter | Meaning |
| --- | --- |
| `rev` | The revision; empty is `trunk()` |
| `path` | Empty: the root; ending in `/`: that directory; otherwise a file, shown beside its directory |
| `line` | A selected line of the file, from 1 |
| `symbol` | An open search |
| `at` | The operation to read at; empty for live |

**A revision follows a change.** Links from a change name it by its change id,
so the tree at each operation is the commit the change had then: scrubbing
through a change's snapshots shows each one in turn, and scrubbing `trunk()`
shows the destination as each landing left it. A commit id pins one tree
whatever the point.

**`at` is the scrubber's point.** Every read passes it, so the listing, the
file and the search describe one view. Live, with no `at`, the page reads
again on each new operation, paced like the Audit page: one read in flight,
at least 250 ms apart.

A change's detail has **Browse files**, at that change or, when the smartlog
is pinned to an operation, at that operation. Every change an operation
touched has a **files** link at the operation, so "the tree at any snapshot"
is one click from the snapshot's operation. An abandoned change has none: it
is not visible at the operation, and its commit is at the parent.

### How far back it reads

As far as the operation log keeps. An operation id from before a garbage
collection still reads until a later collection ages it out; then the read
fails `OPERATION_NOT_FOUND` and the page shows the daemon's error under the
banner, with its **Back to live** link. A commit garbage collection deleted
fails the same way.

A revision that names no commit at the point (a change created later, or
abandoned) is `REVISION_NOT_FOUND`: the page says "`<rev>` names no commit at
this point" and keeps the scrubber. A divergent change at the point is
`AMBIGUOUS_REVISION`, whose error lists the commits.

## What one read costs

A read lists the directory of `path` (`path` itself when it is empty or ends
in `/`, else its parent) and, when `path` names a file, reads it when the
file's content changed.

| Read | When | Bound |
| --- | --- | --- |
| `ListFiles { path: dir, page_size: 1000 }` | every read | one directory, 1,000 entries a page; **Show more** pages on, at most 5,000 entries held |
| `ReadFile { revision: <listing's commit_id>, limit: 262,144 }` | only when the file's type and `file_id` in the listing are not cached | 256 KiB shown at most; 16 files cached by type and `file_id` (content-addressed, so never stale; the type too, since a symlink and a file can share a blob) |
| `SearchSymbols { limit: 50 }` | only when `symbol` is set and the listing's commit changed since the last search | 50 definitions, 1,000 names |
| `IndexSymbols { wait: 2 s }` | only when a search answered `SYMBOLS_NOT_INDEXED`, then until the pass is done or two minutes pass | one round per page; the daemon runs one pass per tree and two at once |

So a scrub step is one directory listing, plus one file read only when that
file changed between the two points, plus one search only when the tree
changed and a search is open. A file whose parent directory has more than
1,000 entries and is not on the first page is read on every refresh, because
the listing has no `file_id` to compare.

### What a file shows

| The file | Shown |
| --- | --- |
| Text | Its first 256 KiB as text with line numbers, decoded as UTF-8 with replacement characters; a longer file says "Showing the first 256 KiB of N bytes" and ends at a line |
| A NUL byte in its first 8,000 bytes | "Binary file, N bytes"; nothing is drawn |
| A symlink | "Symlink to `<target>`"; never followed |
| A submodule | "Submodule at `<file_id>`"; never read |
| A conflict | jj's materialization with markers, noted "conflicted"; never cached |

There is no syntax highlighting. A file of several thousand rows scrolls
inside its pane, sideways for a long line, never the page.

## Symbol search

The **Find symbol** form searches definitions whose display name starts with
the text, ASCII case ignored: `pars` finds `parse`, `Parse` and `parser`.
Names equal to the text come first, then names equal to it ignoring case,
then the rest by name, each name's definitions in jj's path order. It lists
at most 50 definitions from at most 1,000 names and says "More match: narrow
the search" when it cut more. References are not searched; `ListSymbols` by
exact name is an agent's tool for those.

The search needs the tree indexed. When it answers `SYMBOLS_NOT_INDEXED`, the
page indexes that tree itself, shows "Indexing symbols for this tree: n of m
files", and searches again when the pass is done. The daemon starts one pass
per tree however many tabs, phones or agents ask at once, and runs at most two
at once; every call after the first joins the same pass. A page has one round
in flight: if the point or the revision moves, the round stops at its next
answer and the pass goes on in the daemon. After two minutes the page says
"Still indexing after 2 minutes. The daemon keeps indexing in the background"
and offers **Search again**. Only a search starts a round: opening the page,
listing a directory, reading a file and scrubbing with no search open index
nothing.

`[symbols] enabled = false` in the daemon's configuration turns the index off,
and the page says so instead of searching.

## Characters you cannot see

A file can carry bidirectional overrides or zero-width characters that make it
read differently than it runs ([Trojan Source](https://trojansource.codes),
CVE-2021-42574). The page draws every control character but tab, every format
character (the direction embeddings, overrides and isolates, zero-width
characters, the byte order mark, the soft hyphen) and the line and paragraph
separators as a visible `⟨U+202E⟩` marker titled with the code point, and marks
a line holding one. Entry names, search results, a symlink's target, the
directory, revision and paths the page names, and the Audit page's line text
get the same markers. Removing them would show code that differs from the
file; a marker shows exactly what is there. Lookalike letters (homoglyphs)
are not marked, and the proposal diff's hunks are not yet (#492).

## The Audit link

An opened file links to its Audit page at the exact commit the page read, with
the selected line. So a file opened at a past point is audited as it was then:
the Audit page reads at the head, where a hidden commit still resolves by id
until garbage collection deletes it. [docs/explain.md](explain.md) describes
what that page answers.

## For agents

Every fact the page shows is one API call an agent can make.

| The page | CLI | MCP |
| --- | --- | --- |
| A directory at a revision and point | `reef file list <dir> -r REV --at-op OP` | `list_files` with `revision`, `at_operation` |
| A file | `reef file read <path> -r REV --at-op OP` | `read_file` |
| The scrubber's points | `reef op log` | `list_operations` |
| Symbol search | `reef symbols search <text> -r REV --at-op OP` | none; `query_changes` and `explain` take a symbol |
| Index a tree the page indexes | `reef symbols index -r REV` | none, as before |
| The Audit link | `reef explain <path> -r <commit>` | `explain` |

`SearchSymbols` and `IndexSymbols` are READ, so a web session and a paired
phone's token can call them, as any READ caller can. The page's own index
rounds are bounded by the daemon's single pass per tree, its two passes at
once and the index's size cap, and only a search starts one.

In developer mode the page shows the `reef file list`, `reef file read` or
`reef symbols search` command behind what it shows, with a **Copy** button.
