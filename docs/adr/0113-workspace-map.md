# 0113. The workspace map: ADR 0079's overlap read for every active workspace, and the last hour's landings

- Status: accepted
- Date: 2026-12-07
- Ticket: R3.36 ([brief](../dev-tickets/phase-3/R3.36-map-view.md))
- Builds on: [0079](0079-overlaps.md) (the overlap itself: candidates, landed lines, the path cache), [0045](0045-brief-json-by-default.md) (the brief form), [0100](0100-landing-queue-order-and-web-budget.md) (the budget it raises)

## Context

The design asks for a **Map**: "the repository tree as a surface with agent activity shown spatially: which directories are hot now and which workspaces are where. Two agents in the same area are visible before they conflict, so the interface warns while avoiding the conflict is still cheap." Its open questions add that presence is deliberately not persisted, so a map's accuracy would degrade exactly when the fleet is busiest.

Most of the warning already exists. ADR 0079 computes, for one workspace, the other open changes that change the paths its change changes: candidates are `mutable() ~ (::@ | @::)`, each candidate's paths come from a cache keyed by commit id, stacked work and paths landed in substance drop out, and the result is at most 10 changes of at most 10 paths each. Agents see it in `reef status`, `reef here`, `reef ws inspect` and MCP `get_status` and `get_workspace`. ADR 0079 left the fleet view open on purpose: `ListWorkspaces` carries no overlaps, because listing every workspace's would compute them all on each call, and "R3.36's map view decides its own".

So this ticket defines no second warning. The map's warning is ADR 0079's overlap read for every active workspace at one head, and the pair the map flags is the pair each agent's own `reef status` names. That answers the design's worry as well: the warning comes from jj's commits, which are persisted, so presence load cannot degrade it. Presence paints only the heat ("hot now"), which is allowed to be approximate.

Nothing answered "where is every active workspace's change, and which of them overlap" in one call. The web could compose one `GetWorkspace` per workspace per refresh (each also computing the step, the lifecycle, `behind_trunk` and a disk walk), and presence `EDITING` entries say only what recent snapshots wrote (at most 64 paths, gone 60 s after the last snapshot).

## Decision

1. **The warning is ADR 0079's, at file level; the surface is directories.** Two workspaces are warned about when their changes change the same file (less stacked work and paths landed in substance), exactly when each one's `reef status` names the other. Two workspaces in one directory on different files are shown side by side on the directory's row and not warned. A directory-level or symbol-level second definition would make the page and `reef status` disagree; the latter is #329.
2. **The surface is an activity tree.** Under a focus directory (the root by default): the focus's own directories from `trunk()` as collapsed rows, and every directory and file an active workspace's change touches, or a live `EDITING` entry names, expanded to that depth. Directories first, then files, each by name, so rows never reorder and new ones only insert. One `GetWorkspaceMap` and at most one `ListFiles` per read. A treemap would need the whole tree's file counts and would reflow as weights change.
3. **One new READ RPC, `WorkspaceService.GetWorkspaceMap`**, at API revision 67, with `reef ws map [PATH]`. One read job at one head: each active workspace's changed paths from `PathCache`, rolled up to at most 100 areas, and its overlaps from `overlap::find` with one active set and one path cache for all of them. Two flags on `ListWorkspaces` would page each page's own head, be refused at an operation, and need a total cap the message has no shape for.
4. **Heat is live `EDITING` entries, observed and declared, plus the last hour's landed paths.** A daemon entry (published after a snapshot) marks its paths "editing" until it lapses 60 s after the last snapshot; a client entry (a harness hook declaring intent before the edit) marks its paths "about to edit" for its 5 minutes. A path trunk changed in the last hour is "landed". Each is a shape and a word, never a state color, and none animates.
5. **The landed paths come from one trunk diff in the same read**: trunk's tree against the tree of its newest commit written before the hour (its first-parent chain, at most 200 commit loads), cached per repository by trunk and base commit. It sees the landing service's landings, a forge merge fetched into `main@origin`, and a person's push alike; it costs one tree diff per new landing, not one page-side read per landing; and agents get it through the same call. It does not say which change landed a path (the landed history, R3.47, does) and misses a path changed and changed back within the hour.
6. **Declared intent is heat, not a warning.** A declared edit of a file another workspace changes shows as "about to edit" on that row, beside the other workspace's avatar, but does not enter the "Same files" list. The pair enters it at the first snapshot after the write, as it does in each agent's status.
7. **Agents get the same facts**: `reef ws map [PATH]` and the MCP tool `get_workspace_map`, named for its RPC as the other reads are. The tool's measured cost raised the `tools/list` bound from 27,412 to 28,000 bytes, argued in `tests/mcp.rs`. There is no push: an overlap event stays #330.
8. **"Same files" lists pairs of active workspaces on the map**; a pair appears when either workspace's list names the other, with the shared paths of both lists merged. Overlaps with released workspaces' unlanded changes, and with other open changes within `max_age`, are in the selected workspace's detail, exactly as its status lists them.
9. **Live only.** The tab drops `at` and is not in `AT_OPERATION`: presence has no past, and ADR 0079 computes no overlap at an operation.
10. **The web budget rises to 700 KiB of JavaScript and 800 KiB of assets**, the user's figures, with Vite's warning at 717 kB. The map page and R3.40's remaining work share the headroom.

Bounds: at most 200 workspaces listed (newest written first, `workspace_count` says how many matched), 100 areas each, 10,000 paths per change, 10 overlaps of 10 paths each, a landed walk of at most 200 commits with at most 10,000 paths, and one job on one read-pool permit, stopped when the RPC is dropped. A workspace whose change changes nothing under the requested path is not listed, and never snapshot: each is as of its last recorded snapshot.

## Consequences

- A fleet's positions and warnings are one read, computed from commits at one head, with the cost of one warm `overlap::find` per listed workspace (5.6 ms for 21 workspaces on `large`, warm; `map_open_changes` in `docs/benchmarks.md`) and about 180 ms at the 200-workspace cap (178 ms with every pair overlapping, 145 ms with none; `overlap_cost`, corrected by #515), on one read-pool permit.
- The path cache now also holds active workspaces' own working-copy commits, which `GetStatus` already put there for any workspace whose status was read; a cold cache after a daemon start diffs each working copy once, as the first status after a start does.
- `LandedCache` holds one entry per registered repository: its trunk and base commit ids and at most 10,000 paths.
- The page's reads happen once per burst of operations, spaced by four times the last read's time, one in flight; a `ListFiles` only when trunk or the focus changes; presence changes re-render rows and read nothing.
- Anything a page shows is one call an agent can make (`reef ws map`, `get_workspace_map`, `reef presence watch --kind editing`, `reef file list`).
- `GetStatus` and `GetWorkspace` are unchanged; `overlap.rs` reads its active set and the workspaces on each overlapping change once per map read, and once per status or inspection as before.
- A pair can show where one side's status is quiet, when that side's content at the shared path equals trunk's; each side's own list is in the detail, so the difference is visible.
- The landed hour is read from committer times, so a backdated or clock-skewed trunk commit can end the walk early or late; the cap bounds the cost either way.
- Every agent pays the new tool's bytes in its context at session start, and every raise of the bound needs its argument.

## Alternatives

- **Also warn when two workspaces change files under one directory at least N components deep** (decision 1 (b)). Computed in the page only, so the page and `reef status` would disagree.
- **Symbols** (decision 1 (c)): tell different functions of one file apart. That needs the symbol diff on the read path; #329.
- **Tiles, or a squarified treemap weighted by files** (decision 2). A deep hot spot is several clicks away, or the page needs a `ListFiles` per directory and reflows as weights change.
- **Two flags on `ListWorkspaces`** (decision 3 (b)): reuses the message, but pages bind to filters and each page reads its own head.
- **No API change** (decision 3 (c)): presence plus one `GetWorkspace` per workspace per refresh. Positions vanish between snapshots and the cost grows with every field `GetWorkspace` gains.
- **Heat without landings** (decision 4 (a)), or from each workspace's last snapshot time only (c). The first misses what just landed; the second is not presence-driven.
- **A `GetDiff` per landed change from the operation window** (decision 4 (b) as first put). A read per landing per page, blind to landings recorded before the page opened or merged on a forge, and nothing for agents.
- **The history index** for landed paths. Its worker lags a busy change by up to 60 s and can be off.
- **List a declared edit of a file another workspace changes** (decision 5 (b)): the earliest signal, but page-only, and it can warn falsely about stacked work.
- **No MCP tool** (decision 6 (a)): the actionable part is already in `get_status`, but an agent about to start in a directory could not see the fleet except through `reef ws map` in a shell.
- **An overlap event as a presence kind** (decision 6 (c), #330): live, but it puts overlap work on every snapshot path and roughly doubles this ticket.
- **Every overlap in "Same files"** (decision 7 (b)): noisier; a week of squash-merged changes once warned every agent here, which #398 and #448 then narrowed.
- **A time axis** (decision 8 (b)): positions at an operation, without heat or warnings, and a second code path in the daemon.
- **Keep the 650 KiB budget** (decision 9 (a)) with at most 20 KiB for this ticket: that left too little for R3.40 and R3.29.

## Amendment, 2026-12-10 (#515): the cost at the cap

The Consequences' figure was an estimate, and it was ten times too low. Measured with `overlap_cost` on an M2 Max, `Preset::Small`, at 200 active workspaces, warm, one map read cost 3.13 s when every pair overlapped and 2.11 to 2.13 s when none did. The cause was jj's store keeping 100 commits: past 100 working copies each of the 200 `overlap::find` calls read every working copy from git again.

One read now shares a per-read commit memo, `overlap::Commits` (ADR 0079's amendment), so the 200 finds, the read's overlap pass, load each commit once: 178 ms with every pair overlapping and 145 ms with none, and 20.2 / 53.9 ms at 50 / 100. A second run measured 194 and 149 ms at 200. The map page keeps its own list from this read, and the cost of a pair's disappearance is no longer paid by a landed workspace: a workspace whose own change trunk holds forms no pair, so "Same files" clears when either change lands. `docs/benchmarks.md` has the table.
