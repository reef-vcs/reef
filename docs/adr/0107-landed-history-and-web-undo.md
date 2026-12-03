# 0107. Landed history and undo in the web UI

- Status: accepted
- Date: 2026-12-03
- Ticket: R3.47

## Context

The design asks for two history views, "the curated landed history and the raw operation log, with a timeline to scrub and revert from", and says the landed history is "a curated projection that policy produces at landing time". The raw log and its scrubber existed (R2.21), and R3.37 explains any change from Reef's records, but the web UI had no history of what landed on a destination. A person who found an agent's bad operation in the feed had to go to a terminal to undo it: the web listener refused `UndoOperation`.

R3.13's landing records cannot be the history. `ListLandings` orders by when a landing was asked for, a priority reorders the queue, it has no filter by operation or finish time, and a landing's row is written just after its operation. The destination bookmark is the projection (R3.16), and jj reads it exactly at any operation.

`UndoOperation` never undoes a landing, a batch, a publish, a fetch, a comment or a conflict assignment, and refuses an operation that later work changed again (`OPERATION_SUPERSEDED`) rather than merge it.

## Decision

**The landed history is the destination's first-parent history at an operation.** `/repos/<repo>/landed` reads `first_ancestors(trunk()) ~ root()`, or a named bookmark's, with `ListChanges` at the scrubber's operation, 50 commits a page and 1,000 at most. Each commit is explained by `ExplainChanges`, which names the newest landing that landed its change and the evidence that landing pinned. A commit counts as a Reef landing only when its landing was onto this destination (for the trunk, the local bookmark on its head that `trunk()` would choose), and changes landed in one operation are grouped, and consecutive commits Reef did not land fold into one row. A merge from a side branch is one commit on the first-parent path, so its side's commits are never shown as landings. Live, the page reads only on LAND, UNDO, FETCH, EXTERNAL and IMPORT_REFS operations, one read or older page at a time, keeps an explanation once it names a landing, and reads again up to three times, a second apart, when a landing's record has not arrived yet. No read RPC is added (decision 4).

**One timeline over two views.** Both pages are under the Activity tab. An `Operations | Landed` switch on each keeps `?at=`, and the header's scrubber moves `at` on either page (decision 3).

**A web undo is the allowlist's `undo` row, with a passkey touch.** Through the web listener, `UndoOperation` names no workspace and carries `presence`: a user-verified assertion by any live passkey of the daemon's default person identity, over SHA-256 of the PAE of its own payload type, `application/vnd.reef-vcs.undo`, and `undo\n<repository id>\n<operation's full id>\n`. The daemon resolves the request's operation to its full id once, checks the touch over that id at the web listener's exact origin with a rising sign count, refuses a second approval of the same operation by a passkey that keeps no sign count, and undoes that id. An identity with no live passkey is `PASSKEY_REQUIRED` (`has_passkey`). `presence` through the socket is `PASSKEY_NEEDS_WEB`, and through the remote listener `PASSKEY_OVER_REMOTE`. A paired device never undoes (decisions 1 and 2).

**The daemon's refusals stand.** Landings are not undone, and the landed history says so beside each landing. The activity pane shows why for each kind of operation the daemon never undoes, instead of a button that would waste a touch; an operation the daemon refuses only when it looks (an outside jj command that moved git's HEAD) costs a touch and shows the daemon's answer. When an undo is refused as superseded, the pane lists the later operations on the same changes, newest first, to undo first.

**The undo's audit is its operation and an audit line.** The operation records the web UI session, as every web write's does (R3.31), the inverse transitions of a lifecycle undo record it too, and the daemon writes one `reef_daemon::identity::audit` line naming the passkey, its identity and the operation. No table records web undos.

## Consequences

- API revision grows by one (`UndoOperationRequest.presence`), with no migration. The MCP tool and `reef undo` send no presence, and `tools/list` does not change.
- An identity with no passkey can be given its first one by any web UI session (R3.43's trust on first use), so a leaked session can add one and then undo. S-348 records this: every undo is an operation naming the session, is logged with the passkey, and is itself undone in one touch.
- A passkey that keeps no sign count (a synced passkey) signs every touch over one operation with count 0, and an ECDSA signature can be re-encoded, so a spent touch is the passkey's approval of that operation, not its signature: the daemon remembers the newest 4,096 while it runs. Such a passkey undoes an operation from the web UI once (`spent` after that; an undo the daemon refuses before it writes its undo operation gives the approval back); undoing it again, after its undo was undone, is the terminal's. After a restart, a captured synced touch can undo its operation once more; the replay needs the assertion from the page, and one more undo takes it back.
- The landed history explains the first page's commits without a landing again on each live read, because a landing's row is written after its operation. On a trunk whose newest 50 commits came from outside Reef, each landing, undo or outside write explains up to 50 commits again (S-352).
- The bundle grows by 16,638 bytes of JavaScript, from 551,802 to 568,440, of the 614,400 the budget allows.
- Landing a revert from the landed history is PR 2 of R3.47, which adds a section to this record.

## Alternatives

- **`ListLandings` with a new order and a finish-time filter**: needs an index migration, scrubs by time instead of by operation, and shows nothing landed outside Reef.
- **Restoring the repository to a point** (`jj op restore`): reverts every agent's later work at once.
- **A passkey the trunk's policy pins**, as a web landing needs: a web undo would then be refused in every repository without `[passkeys]`, and an undo is not evidence the policy weighs.
- **An RPC composing the landed history**: fixes the page's layout in the API (ADR 0100, ADR 0104).
- **An approval, as a sign-off takes**: there is no statement to sign and no key to certify, and it needs a request round trip and two minutes of memory; a challenge derived from the request, as `RemovePasskey`'s is, is enough.
