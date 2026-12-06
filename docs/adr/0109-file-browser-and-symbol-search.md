# 0109. File browser with time axis and symbol search

- Status: accepted
- Date: 2026-12-05
- Ticket: R3.38

## Context

The design says the file browser "stays but gains a time axis and symbol search, because that is how humans navigate agent-sized histories", and its row asks to "browse the tree at any snapshot, scrub along the operation log, and search by symbol using the symbol index. Each file links to its audit view." The web UI had no file browser, and the pieces it needs existed separately:

- `ListFiles` reads one directory of any revision at any operation, paged to 1,000 entries; `ReadFile` reads one file, up to 1 MiB a call, at any operation. Both are READ and open to a web session and a paired phone, and a read at an operation shares the head's commit index (R2.12), so a scrub step costs a view load, not a reindex.
- R2.21's header scrubber writes `?at=<operation>` on the pages that opt in.
- R3.37's Audit page reads a file at a commit and links from each changed file.
- `SymbolService.ListSymbols` finds a file's occurrences by `path`, and one display name or SCIP string across a tree by `name` or `symbol`. The name is exact and case-sensitive, so a search box that finds nothing for `pars` when `parse` exists is not a search.

A browser that reads any file at any retained operation reads nothing a web session or a read token cannot already read: `ReadFile`, `ListFiles` and `IndexSymbols` are READ, and both listeners pass every READ RPC. The missing pieces were the page, the links to it, and a search.

## Decision

**The page browses a revision's tree at the scrubber's operation over the existing reads.** `/repos/<repo>/files?rev=&path=&line=&symbol=&at=` lists one directory with `ListFiles` and shows one file with `ReadFile`, both with `at_operation` and `skip_snapshot: true`, so the listing, the file and the search describe one view. `rev` is a revision naming one commit, `trunk()` when empty; a link from a change names it by its change id in reverse hex, so the revision follows the change across its snapshots. A commit id pins one tree at every point. The page never snapshots.

**A scrub step costs one listing, plus a file read only when its blob changed.** `ListFiles` is asked for 1,000 entries a page, at most 5,000 held. `ReadFile` is asked for 256 KiB, and only when the file's type and `file_id` in the listing are not in the page's cache of 16, keyed by type and `file_id` (content-addressed, so never stale; the type too, since a symlink and a regular file can share a blob). A file shows its first 256 KiB cut at the last newline; a file with a NUL in its first 8,000 bytes is binary and never drawn; a symlink shows its target and is never followed; a submodule is named and never read; a conflict is drawn with jj's markers and cached by nothing. Text decodes as UTF-8 with replacement characters. There is no syntax highlighting.

**Invisible characters are drawn as markers (S-361).** Every control character but tab, every format character (`\p{Cf}`) and the line and paragraph separators are shown as a visible `⟨U+XXXX⟩` marker titled with the code point, in file text, entry names, search results, a symlink's target, the paths and revision the page names, and the Audit page's span text. Removing them would show code that differs from the file; a marker shows what is there.

**`SymbolService.SearchSymbols` finds definitions by the start of their name (API revision 62, S-362).** A new READ RPC returns definitions whose display name starts with `query`, ASCII case ignored, in a revision's tree or under `path`: names equal to `query` first, then names equal to it ignoring case, then the rest by name ignoring case; each name's definitions in jj's path order, then by position. Matching is one scan of the `names` table with `LIKE '<query>%' ESCAPE '\'`, the query's `\`, `%` and `_` escaped so they match themselves; SQLite folds ASCII case only, which is what the RPC promises. It reads at most 1,000 names and returns at most 200 definitions (0 means 50), with no pages: `truncated` says more matched. As a name query of `ListSymbols`, a tree not `COMPLETE` is `SYMBOLS_NOT_INDEXED` with `commit_id` and `missing`, and each hit is checked against the tree so an older version's definition never appears. References are not searched; a person searching a symbol wants where it is defined. `SearchSymbols` never indexes: an agent decides when to spend the CPU, and `reef symbols search` is the CLI's answer. No MCP tool: `tools/list` is at its budget, and `query_changes` and `explain` already take a symbol.

**The page indexes an unindexed tree on a search, through `IndexSymbols` (S-363).** A search answered `SYMBOLS_NOT_INDEXED` starts `IndexSymbols { revision: <the listing's commit_id>, at_operation, skip_snapshot: true, wait: 2 s }`; the daemon starts the tree's pass or joins the one in flight, so two tabs, a phone and an agent's `reef symbols index` share one pass, and at most two passes run at once. The page runs one round at a time, shows `files_indexed` of `files`, polls every 2 seconds and gives up after 2 minutes with **Search again**; it abandons the round when its point or revision moves and never queues points it passed. Only a search starts a round: opening, listing, reading and scrubbing with no search open index nothing. Every caller of the page may trigger it, read tokens included, because `IndexSymbols` is already READ and a leaked token could call it directly; the page makes it happen without a click.

**Each opened file links to its Audit page at the commit read.** The link is `auditHref({ repo, path, rev: <commit_id>, lines: line })`, so a file opened at a past point is audited as it was then; the Audit page reads at the head, where a hidden commit still resolves by id.

**A change's detail and an operation's touched changes link to their tree.** The change detail links its tree at the revision's change id; each change an operation touched links its tree at that operation, which is "the tree at any snapshot" one click from the snapshot's operation.

**The web budget is 650 KiB of JavaScript and 750 KiB of assets (the user, 2026-12-04).** The raise is made by whichever of R3.23 and this ticket's PR 2 lands first; the other rebases onto it. There is no per-ticket allowance, and no lazy chunk to hide the page's growth in: the app is one script.

## Consequences

- API revision grows by one for `SearchSymbols`, with no migration and no schema change: the symbol index is a cache, and the query uses its existing tables. `reef symbols search` needs a daemon of revision 62; `tools/list` is unchanged.
- The search's cost is bounded, not fast: a one-letter query reads 1,000 names and one indexed statement per name until 50 definitions. The bench rows `search_prefix` and `search_one_letter` record it; `search_one_letter` on `medium` is slower than the 20 ms target because of the number of names a single letter matches (S-362).
- The page holds at most 5,000 entries, 16 files of at most 256 KiB and one search answer. A file whose parent directory holds more than 1,000 entries and is not on the first page is read on every refresh, because there is no `file_id` to compare; that is accepted.
- The page adds about 9 to 11 KB of JavaScript in PR 2; its measured bytes are reported in that pull request.
- `IndexSymbols` from the page is one round per page and joined by the daemon; the pass is not cancelled, and later searches find it complete. A reader could already start one; the page makes it happen without a click.
- The revision following a change by its id shows each snapshot, which is what "browse the tree at any snapshot" asks; a commit id pins one tree.
- A point from before a GC reads until a later GC ages it out, then fails `OPERATION_NOT_FOUND`, and the page shows the daemon's error with its back-to-live link. A revision that names nothing at the point is `REVISION_NOT_FOUND`; a divergent change is `AMBIGUOUS_REVISION`.
- The one-script rule stays: the page has no lazy route chunk.

## Alternatives

- **Exact names only, through `ListSymbols`.** No API change and no PR 1, but a search box that needs the exact, case-sensitive name finds nothing for what people type (decision 1 (c), not taken).
- **A case-sensitive prefix through the `names` index.** Cheaper on a huge cache, but `parse` never finds `Parser` (decision 1 (b), not taken).
- **Substring or fuzzy matching.** A bigger index change, out of this ticket (decision 1 (d), not taken).
- **A field on `ListSymbols`.** `ListSymbols` pages in path order with a path cursor; a prefix search orders by name and is bounded instead of paged. Mixing both contracts in one request would make each harder to read.
- **`SearchSymbols` indexing a missing tree itself.** That would turn every search by every caller into possible CPU work, and need either a held-open call or a second answer shape; the page calling the existing `IndexSymbols` reuses the single flight and the two-pass cap (decision 3).
- **A per-file history strip** (decision 2 (b)), syntax highlighting, a diff between two points, a file outline, selecting a workspace's `@`, and indexing landings in the background: out of scope.
- **An MCP tool for the search.** `tools/list` is at its budget, and agents have the CLI (decision 4 (b), not taken).
- **A 12 KiB allowance under the unchanged 600 KiB budget.** The user raised the budget now for both web tickets instead (decision 5).
