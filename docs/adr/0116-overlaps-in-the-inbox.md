# 0116. Overlaps in the inbox

- Status: accepted
- Date: 2026-12-10
- Ticket: #515 ([brief](../dev-tickets/phase-3/issue-515-overlaps-in-the-inbox.md))
- Builds on: [0079](0079-overlaps.md) (the overlap), [0088](0088-triage-inbox.md) (the inbox's buckets and rules), [0091](0091-watching-the-inbox.md) (the board and its triggers), [0113](0113-workspace-map.md) (the map's read and its pairs)
- Amends: [0088](0088-triage-inbox.md), [0091](0091-watching-the-inbox.md)

## Context

The issue asks for "a Watching item when two active workspaces' changes change the same file, so a person is told without opening the map". R3.36 built the map and left the inbox out on purpose (decision 7 (a)): the map's "Same files" is the pair, and the page is where it was shown.

The same read makes it affordable. `map::pairs` reuses the map's own read: the same active set, the same 200-workspace cap, the same `overlap::find` calls. Before #515 that read cost 2.1 to 3.1 s at 200 active workspaces, because jj's store keeps 100 commits and each find reloaded every working copy; the per-read commit memo and the landed-`@` rule took it to 145 to 178 ms (ADR 0079's amendment, [benchmarks](../benchmarks.md)). Without that, an inbox read in a large repository would have cost seconds.

Two properties make the item safe to add to a page a person leaves open all day. It is Watching, so it never notifies: an overlap is the agents' to resolve, and each agent's own `reef status` already names it. And it is read from commits, not presence, so a busy fleet cannot make it flicker more than the commits do.

## Decision

1. **The pair is ADR 0079's overlap, as the map names it.** `map::pairs` runs the map's own fleet read at head (`fleet`, the map's 200-workspace cap and one `overlap::find` per listed workspace, one commit memo for the read), then `pair_up` ports `map-logic.ts`'s rule: for each listed workspace W and each active overlap of W with another listed workspace P, one pair {W, P}, the smaller workspace id first, the paths both directions list merged in string order and cut at 10, the count the larger of the two `path_count`s and at least the merged number. A test checks that the inbox's pairs equal the ones `GetWorkspaceMap`'s response forms. The map page keeps computing its own.
2. **One Watching item per pair, keyed by the two workspace ids.** The key is `overlap:<repo>:<first>-<second>`, so it stays the same through every snapshot, a move to a new change and a daemon restart, while the pair stays open. A pair that closes keeps its dimmed row until the person shows the new ones: one that re-opens before then replaces that row in place, and one that re-opens after is a new arrival behind the count. The record is `WorkspaceOverlap`: each side's workspace id, owner, purpose and change, the shared paths and their count. No commit id or write time is on it, since those change with every snapshot and would make the item read as changed each time.
3. **Watching, with no raise and no notification.** The reason is `OVERLAP`, the bucket Watching, and `raised` is always 0: `raises::episode` numbers needs-you-now only, so a pair writes no ledger row. The desktop app, `reef inbox watch`'s `new` and R3.40's Web Push announce nothing. A person finds it in the inbox, and the item links to the map at its first shared file, where the map's own "Same files" line links.
4. **The item is live: triggers and a settle.** `Object::Overlap` reads on every operation kind that can move a working copy, trunk or the active set (`SNAPSHOT`, `EDIT`, `CREATE_WORKSPACE`, `RELEASE_WORKSPACE`, `MOVE_WORKSPACE`, `ABANDON`, `UNDO`, `IMPORT_REFS`, `EXTERNAL`, `OTHER`, `LAND`, `BATCH`, `REBASE`, `FETCH`, `REVERT`), and on no presence kind. A snapshot or a file edit comes with every write an agent makes, so it marks its repository for a read 5 seconds on and the ones in between join that read; at 200 workspaces that is one 0.2 s read per 5 s, about 4% of a core, while a stream is open and nothing when none is. Every other trigger reads at once, paced as before (ADR 0091).
5. **At most 20 pairs per repository, the longest-standing.** The cap is chosen by the newer workspace's creation, ties by key. Within its bucket every pair lists ahead of the other items, ties by key, while `since` names when the overlap could have begun. A shown pair leaves only when it ends, so "No longer sharing files" on a dimmed row always means the overlap ended. The 21st waits until one ends. The map still counts every pair, in its "N more pairs".
6. **Nothing is read for a repository with fewer than two active workspaces**, and one read job covers the whole repository, so a one-agent repository pays one database read per inbox read. `GetInbox` and the board both read the pairs through the same `buckets`, one after another with the other sections as today.
7. **No new WRITE.** No RPC is added; `MarkInboxSeen`, the web and remote rule tables and the raise ledger do not change. API revision 70 adds `InboxReason.OVERLAP`, `InboxItem.overlap`, `WorkspaceOverlap` and `OverlapWorkspace`; no migration.

## Consequences

- The read costs the map's plus the inbox's own: nine `GetInbox` reads measured 25.5, 68 and 341 ms at 50, 100 and 200 workspaces with every pair overlapping, and 21.2, 111 and 191 ms with none, in a run under load (ADR 0079's amendment has the quiet map figures). At 200 workspaces, one read per 5 s is about 4% of a core.
- A pair shows under Watching within about 5 seconds of the write that starts it, with both workspaces by short id and owner and the first shared path, and it clears at once when one change stops changing the file or lands (ADR 0079's amendment). A reload or a daemon restart shows the same rows; nothing re-raises.
- A pair's headline holds agent-chosen owners and a path, and the row draws them through `Visible`, with hidden and direction characters as `⟨U+XXXX⟩` markers (S-397).
- The inbox is a pointer, not the warning: it lists at most 20 pairs among the 200 most recently written active workspaces, from overlap lists of at most 10 each, and a failed find is skipped. Each agent's `reef status` and the map remain the warning, and the map counts every pair (S-398).
- A pair can enter and leave when both sides overlap more than 10 changes or the repository has more than 200 active workspaces; its row then dims, and a pair that re-opens before the person shows the new rows returns in place, otherwise behind the count. Accepted and documented.
- A workspace with more than 10 overlaps is not an item by itself: the item is always a pair.

## Alternatives

- **Needs-you-now, with a raise per pair.** A busy fleet would announce a pair with every ordinary write, and a notification a person learns to ignore is worse than none.
- **A read on every snapshot.** At 200 workspaces that is 0.2 s of work per write, all day, for every open inbox stream.
- **A 30-second timer.** Slower than about 5 seconds by six times, and it reads even when nothing happened.
- **Presence as the source** (S-384). Ephemeral, coalesced under load, and about declared edits rather than changes, so it would disagree with `reef status`.
- **A cache of pairs keyed by operation.** Every trigger is a new operation, so it would miss on every read; the cost was reloading commits, and the memo goes there.
- **The 20 newest, or no cap.** Rows would reorder under the cursor, and a dimmed row would stop meaning the overlap ended.
- **The map page computing the inbox's list.** The issue requires the inbox to agree with the map, and two computations drift; one read with two consumers does not.
