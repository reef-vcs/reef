# Audit and explain

`reef explain` answers why code exists: for a line, the change that wrote it and the record behind that change; for a symbol, every change that touched it, filtered by agent, model and time.

```sh
reef explain src/parser.py --lines 40-52
reef explain src/parser.py --lines 40 --text -o json
reef explain --symbol Parser#parse --model example/model-x --since 30d
reef history src/parser.py --model example/model-x
```

`ExplainLines` and `ExplainChanges` are the READ RPCs behind it, on `HistoryService`. The web UI's Audit page at `/repos/<id>/audit` shows the same answers, and a selected change's files link to it.

## Why a line exists

A line's **origin** is the commit jj's annotator names for it: the nearest ancestor of the revision, within every commit, whose diff against its parents introduced the line. Reef runs jj's annotator at read time and never stores the answer. It reads the whole file, so a file changed by thousands of commits costs seconds; files over 1 MiB are refused, and an answer holds at most 1,000 spans.

The **explanation** is of the origin's change, about the origin commit. For a landed line the origin is the landed commit on trunk, whose change id the landing kept, so every record of the change is found. A line in the caller's own uncommitted work is attributed after the workspace is snapshotted.

Each change's answer joins what Reef recorded, which no single store holds:

| Field | From |
| --- | --- |
| Subject and author | the commit, from jj |
| Outcome | `LANDED` in `::trunk()`, `OPEN` when visible, `ABANDONED` when the change has no visible commit |
| Provenance | R3.04's newest 200 records of the change, about the commit, re-verified at this read |
| Instructions | the `instruction_sha256` values the verified records declared, newest first, at most 10, each with the newest instruction comment whose text has that hash |
| Landing | the newest landing with outcome `landed` that has a row for the change, preferring the landed commit asked about |
| Evidence | the evidence that landing pinned for the change, at most 20 |

A record whose signature does not verify never names an instruction: a record that does not verify never speaks for a side. A comment found by hash is a **match of declared hashes**, not proof: the client declares the hash into provenance, and Reef never verifies the declaration. A prompt a person gave a harness is never in Reef, so its instruction has no text (S-319, S-320).

An evidence line names its target, when it has one, and an object about a tree other than the change's queued, tested or landed tree ends `reused from tree 1a2b3c4d5e6f`: the landing counted a trusted verdict from a related tree for the targets the change cannot affect ([policy](policy.md#unaffected-targets), R3.18). The JSON answer already carries `tree_id` and `target`.

An abandoned change and an id Reef never saw look the same from here: neither has a visible commit, so both are explained as `ABANDONED` from whatever records Reef holds (none, for an unknown id).

## A worked example

Two workspaces change one file:

```text
1  def parse(x):
2      return x.strip()          # workspace X, model m-x, task T-1
3
4  def render(y):
5      return "" if y is None else str(y)   # workspace Y, model m-y, task T-2
```

Line 1, 3 and 4 were written before Reef and have no record. `reef explain lib.py` prints every span first, then one block per change:

```text
1   oppmrwxs     initial import
2   xxlwosox     strip x
3-4 oppmrwxs     initial import
5   wppnonrv     handle None
oppmrwxs  no provenance: written outside a Reef workspace
  author tester <tester@example.com>
xxlwosox  strip x  landed (lnd_… into main, 2026-11-29 18:41)
  agent tester@host as person arsood (bound), model example/model-x, task T-1
  evidence: none pinned
  1 records in 1 session
wppnonrv  handle None  landed (lnd_… into main, 2026-11-29 19:03)
  agent tester@host as person arsood (bound), model example/model-y, task T-2
  instruction 95d896100a29…  "also handle None" (cmt_…, human)
  evidence: signoff pass arsood
  2 records in 1 session
```

The first change has no record: it was written outside a Reef workspace, and the block says so and names its author.

## Symbol mode

`reef explain --symbol S` asks R2.16's history index which changes touched `S`, then explains each. `--by` filters by agent, `--model` by a model a provenance record declared, and `--since` and `--until` by when a record was written. The model filter is resolved through provenance, because the history index holds no models; `reef history --model` uses the same filter. Symbol mode is the only mode that needs the history index, and it needs the symbol index.

## What annotation cannot tell

- A moved or re-indented line is attributed to the commit that moved it.
- A line restored after a revert is attributed to the restoring commit.
- A renamed file starts at the rename: jj's annotator does not follow copies.
- A squash merge on a git host makes a new commit with a new change id and no records. The answer names that commit and says it has no record.

## Caps

| What | Bound | Past it |
| --- | --- | --- |
| File size at the revision | 1 MiB | `FILE_TOO_LARGE`, metadata `path`, `size` |
| Spans per `ExplainLines` answer | 1,000 | `spans_truncated`; ask again from the line after the last |
| Changes explained per `ExplainLines` answer | 50, in order of first span | spans still name their change; `changes_total` counts all |
| Changes per `ExplainChanges` request | 100 | `INVALID_HISTORY_QUERY`, field `change_ids` |
| Changes a `models` filter may match | 10,000 | `INVALID_HISTORY_QUERY`, field `models` |
| Provenance records re-verified per `ExplainChanges` request | 20,000 (100 changes × 200 records) | none; see S-323 |

One request explains at most 100 changes, and each explanation re-verifies at most 200 of the change's provenance records: 20,000 DSSE checks per `ExplainChanges` call. The caller must hold READ, and the read pool bounds how many such calls run at once (S-323).

## The web page

`/repos/<id>/audit?path=&lines=&rev=` shows a file's spans; `?symbol=&by=&model=&since=` lists a symbol's changes. Selecting a span opens its change's card beside the table, or below it on a phone: outcome, agent and identity, model, harness, task, each instruction with the comment's text, the landing with a link to its operation in the activity feed, and the pinned evidence. A selected change's files link here, and [the file browser](files.md) links each file the same way.

## History in the web UI

The **Activity** tab holds the repository's two history views, with a switch at the top of each: **Operations**, the raw operation log (R2.21's feed), and **Landed**, the landed history (R3.47, [ADR 0107](adr/0107-landed-history-and-web-undo.md)). The switch keeps the point you scrubbed to, and the header's scrubber moves either view, so both read the repository as of the same operation.

The landed history, `/repos/<id>/landed?dest=&change=&at=`, is the destination's first-parent history, newest first: `first_ancestors(trunk())`, or a destination bookmark's chosen in the **Destination** list when Reef landed onto more than one. A merge from a side branch is one commit, and its side's commits are not shown. Each change Reef landed onto that destination is a row with its subject, its change id, the agent that wrote it and its model, how many evidence objects its landing pinned, who asked for the landing (an agent, a remote token, a person, or a person in the web UI) and when, linking the landing's operation in the feed. Changes landed in one operation sit under one "landed together" line, and consecutive commits Reef did not land fold into one row that lists the first 20. Selecting a change opens its card (above), with links to the change in the smartlog and to the repository as of its landing. Explanations are read now, not as of the point. The page reads 50 commits at a time, up to 1,000, and while live it reads again only when a landing, an undo, a fetch or another jj client or git moves a destination.

A selected operation in the feed has **Undo**. One touch of one of your passkeys approves undoing that operation in that repository ([docs/identity.md](identity.md#passkeys-and-verified-presence)), and the undo reverts what it did, now: what it created goes, what it hid comes back, and the bookmarks and working copies it moved go back, while later operations stay. For the kinds of operation the daemon never undoes, the pane says why instead of offering an undo: landings, batches, publishes, fetches, comments, conflict assignments, workspace adds, releases and moves, git ref imports, and an observed landing. The pane asks the daemon first and says why, so a refusal costs no touch. Each touch is over a challenge the daemon issues when you click, good for that one undo, from this page, for 2 minutes. When later operations changed what the operation did, the daemon refuses it (`OPERATION_SUPERSEDED`) and the pane lists those operations to undo first, newest first. An undo never takes a landing back: when a commit the operation made has since landed (it is on the history of `trunk()`'s bookmark or of a bookmark Reef landed or is queued to land on, locally or on a git remote, or on what a landing left there before the bookmark was renamed, deleted or moved back), or when the operation itself created such a bookmark or moved it onto a commit that is not under where it was, the daemon refuses it before it writes its undo, and the pane names the destination and never offers the button. A landing someone took back by hand still blocks the undo, and the pane says the bookmark moved. A published review branch is not a destination, so its commits still undo. `reef undo <op>` from a terminal needs no touch. A paired phone reads both views and undoes nothing.

A selected change in the landed history has **Revert** ([docs/landing.md](landing.md#reverting-a-landing)): **Revert this change** for a Reef landing, with **Revert the n changes landed together** beside it for a change landed in a group, and **Revert this commit** for a commit from outside Reef. One touch makes a change on the destination's head that takes those edits out and proposes it, over a challenge the daemon issues when you click, good for that one revert, from this page, for 2 minutes; the pane then links its proposal page, where its checks run and Accept lands it. A revert that no longer applies cleanly names the files later changes edited, one the destination no longer needs says so, and when the destination moved since the page read it, the page reads it again and hides the revert until it has read the new head: all three are answered before the passkey prompt, so they cost no touch. At a past point, or on a destination with no local bookmark, the pane offers no revert, and a paired phone reverts nothing.
