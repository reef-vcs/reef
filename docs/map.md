# The workspace map

The web UI's **Map** tab shows where the repository's active workspaces are,
live, and warns when two of them change the same file. It is at
`/repos/<id>/map`, on a computer; a link to it works on a phone too.

The design asks for the repository tree as a surface with presence-driven
activity, "warning when two agents work in the same area". Three things feed
it, and each has one source:

- **Positions** are jj's own state: each active workspace's change and the
  paths under the focus it changes, read at one head by
  `WorkspaceService.GetWorkspaceMap` (ADR 0113).
- **Heat** is presence: what a snapshot just wrote, and what a harness hook
  declared it is about to write.
- **The warning** is ADR 0079's overlap, the same pair each agent's
  `reef status` names: two active workspaces whose changes change the same
  file, less stacked work and paths landed in substance. It is read for every
  active workspace at that same head.

Because the warning comes from commits it does not degrade when presence is
busy, and because positions are commits they survive a restart. The heat is
approximate: presence is not persisted and coalesces under load (S-384).

## The page

| Parameter | Meaning |
| --- | --- |
| `path` | The focus: empty for the root, else a directory ending in `/` |
| `sel` | The selected row: a file, or a directory ending in `/` |

No `at`: the map is live only. Presence has no past, and ADR 0079 computes no
overlap at an operation.

**One line of status** names how many workspaces change files under the focus,
how many agents are editing now ("Waiting for presence." until the stream's
first set is whole), and how many commits landed on the trunk in the last
hour. Quieter beside it: the operation the page read, and how long ago.

**Same files** appears only when there is a pair. Each line names two active
workspaces, each linking to the Workspaces page, and a file both changes,
which links to that file's row. A pair appears when either side's list names
the other, with both lists' paths merged. Everything else an overlap can be is
in the selected workspace's detail, exactly as its status lists it: a
released workspace's unlanded change, or a change with no workspace. The
inbox lists the same pairs under Watching (#515).

**The tree** is under the breadcrumb of the focus. Its first row is the focus
itself, with the totals. Below it: the focus's own unchanged directories
(collapsed, their children not shown), and every directory and file that a
workspace's change touches, that presence names, or that landed in the last
hour, expanded to that depth. Directories come first, then files, each by
name, so the order never depends on activity and a new child can split a
joined row. A directory whose only child is a directory is joined into one
row, as code hosts show such chains (`web/src`). A row's name selects it; a
directory's detail can make it the focus.

| Column | What it holds |
| --- | --- |
| Path | The name, indented by its depth below the focus, the whole path in its `title` |
| Workspaces | The owners of the workspaces whose areas are at or under the row, up to three avatars and `+n`, each titled with its owner and workspace |
| Files | The changed paths those areas hold; a directory area says `(150 files)` |
| Now | One word, and the shape beside it |

**Now** takes the first word that applies:

| Word | Shape | What it means |
| --- | --- | --- |
| about to edit | A dashed hollow dot | A harness hook declared these paths before the write, for five minutes |
| editing | A filled dot | A snapshot wrote these paths in the last minute (60 s after the workspace's last snapshot the entry lapses) |
| landed | A hollow square | The trunk changed this path in the last hour |

There is no color and nothing animates: heat is a word and a shape, as health
is on the workspaces page. The cell's `title` names every word that applies,
with the agents, and for "editing" when the entry was last reported.

The **overlap mark** (`AlertIcon` and a hidden "same files") sits on a file a
pair lists and on each directory above it. Only the listed paths, at most ten
per overlap, are marked; a longer pair's count is in its line.

**The detail** is the selected row's, or the focus's. It names the row's path,
**Show only this directory** for a directory that is not the focus, and
**Browse files** at the trunk. Then, newest written first, each workspace whose
areas are at or under the row: who holds it, its purpose, when it was last
written, the areas under the row (each file opening as that change has it),
its live activity text and editing paths, and its overlaps. Then what landed
under the row in the last hour, with a link to the landed history for which
change landed what. Then agents editing under the row whose change is
somewhere else (a declared edit before the first write). Developer mode adds
`reef ws map` and `reef diff -r` for what is shown, each with **Copy**.

## What one read costs

A read is one `GetWorkspaceMap` at head, on every operation of the repository
that moves a tree or a working copy (a describe, a comment, a conflict
assignment, a transition and a publish ask for none), one in flight and
spaced by its own cost like every live page. The focus's directories come
from one `ListFiles` at the trunk commit, and only when the trunk commit or
the focus changes: a focus that exists only in a workspace's change lists
nothing.

| Bound | Value |
| --- | --- |
| Workspaces the read lists | 200, newest written first |
| Areas per workspace | 100: past that, directories standing for their files |
| Paths per workspace's change | 10,000, in path order |
| Commits walked for the last hour | 200 |
| Rows the page builds | 2,000, then "N more rows: show a directory to see them" |
| Pairs "Same files" lists | 20, newest first, then "N more pairs" |

Presence changes re-render the rows and read nothing.

## For agents

Every fact the page shows is one call an agent can make.

| The page | CLI | MCP |
| --- | --- | --- |
| Where each active workspace's change is, its overlaps, and what landed in the last hour | `reef ws map [PATH]` | `get_workspace_map` |
| One workspace's overlaps | `reef status`, `reef here`, `reef ws inspect` | `get_status`, `get_workspace` |
| Heat (live edits) | `reef presence watch --kind editing --for 0` | none, as today |
| The focus's directories | `reef file list <dir> -r 'trunk()'` | `list_files` |

`GetWorkspaceMap` is READ. It returns nothing a READ caller cannot already
read: `ListWorkspaces` gives every workspace's owner, purpose and change,
`GetDiff` every change's paths and the trunk's, and `GetWorkspace` every
active workspace's overlaps (S-214, S-382).

## Text you cannot see

Paths, owners, purposes and activity text reach the page from workspaces,
which any agent or person can claim, and from presence, which any client can
report. Each is drawn as text, never as HTML: a text node through the page's
`Visible` wrapper, a `title` attribute through its `visibleText` form. Hidden
and direction characters appear as `⟨U+202E⟩` markers either way (S-361,
S-383). The URL parameters `path` and `sel` name READ calls and rows, and are
rendered as text.

## Why the map does not drill

The tree shows every hot path at once, with no drilling and nothing that
reflows when activity moves: a table also reads without sight, and a cold part
of the tree costs the page nothing. A treemap weighted by file counts would
need the whole tree listed, reflow under the cursor, and be hard to read
without seeing it; the activity tree is the brief's decision (ADR 0113).
