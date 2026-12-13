# 0118. One-use touches for web undo and revert

- Status: accepted
- Date: 2026-12-12
- Ticket: #478 ([brief](../dev-tickets/phase-3/issue-478-480-one-use-web-touches.md))
- Builds on: [0107](0107-landed-history-and-web-undo.md) (the web undo and the revert, and their touches), [0085](0085-verified-human-presence.md) (passkeys and one touch per write), [0094](0094-the-pinned-web-origin.md) (a name of each run under `reef.localhost`), [0095](0095-paired-devices.md) (a paired device, and why it undoes nothing)
- Amends: [0107](0107-landed-history-and-web-undo.md)

## Context

R3.47 (ADR 0107) gave the web UI's activity and landed panes an undo and a revert, each with one passkey touch. Both touches signed a challenge the page derived from the request: the repository and the operation for an undo, and the repository, destination, head and commits for a revert. Nothing in the challenge came from the daemon.

#478 says what that leaves open. A touch made and never sent stays valid until the passkey is next used. For a synced passkey, whose sign count reads 0 every time, the daemon remembered the approvals it had spent in memory, so the record of what was used died with the process (S-349, S-355).

The rest of #478, the restart replay, was already closed by #346: each run serves the web UI at a name of its own (`http://<16 hex>.reef.localhost:<port>`), and `verify_assertion` compares the assertion's origin byte for byte (ADR 0094, decision 2). A spike run while writing the ticket sent a synced passkey's touch again after a restart and got `check` `origin`. So the restart half is true only of a page whose origin is stable — a paired device's, which is one more reason undo stays off the phone (ADR 0095, decision 13).

## Decision

1. **The challenge holds 32 bytes the daemon issued, and it lives in a table (the user's decision of 2026-12-12).** `StartUndo` and `StartRevert` draw 32 random bytes, record them in `web_touches` by their SHA-256 with the starter, the page's origin and RP ID, the identity, what they approve (JSON), when they were issued and when they expire, and answer them with the assertion challenge derived from them. The payloads keep their own PAE types and gain the challenge as their second line, base64url without padding, as a device verification's does. A payload of the old form has one line fewer, so no touch made before this change matches a challenge now.
2. **Single use is one `UPDATE`.** A write takes its challenge with `UPDATE web_touches SET spent_at = ? WHERE digest = ? AND spent_at IS NULL AND expires_at > ?`, so two concurrent takes of one challenge cannot both match. When it matches nothing, one read says why: used already, expired, or never issued. The first try takes it, right or wrong: a wrong page, a wrong operation, a failed origin check and a refused write all spend it, and the next try is a new start and a new touch. `Spent` and `unspend` are gone.
3. **The row outlives the process.** A challenge issued before a restart is taken at most once after it, and a spent one stays spent. Caps bound the table: 8 unspent challenges per starter, 256 in all, 1,024 rows in all, the oldest deleted by the start that passes a cap, and every row an hour past its expiry swept at each start and at the daemon's. A start never fails on a cap, and a touch over a deleted challenge reads "no undo was started with this challenge", so the page starts again. Deleting a row can only refuse a touch, never admit one.
4. **A challenge is bound to the page and the session that started it.** The row records `web:<session>` (or `device:<token id>`) and the page's `PageOrigin`, and a take from another starter or another page is refused and leaves the row spent. On the local page this is what refuses a touch sent by another session of the same run, which the origin check cannot tell apart.
5. **Undo and revert stay on the computer (the user's decision of 2026-12-12).** Both are still `DeviceRule::Refused` at the gate, and a device starts no challenge. A paired phone undoes nothing because the activity and landed panes are not laid out for one, and because an undo can rebase other people's changes (R3.26); the nonce removed the third reason, and the row records the device token anyway, so lifting this later is two device rows and the panes' layout.
6. **A refused write costs a touch.** With no `unspend`, an undo refused as `OPERATION_SUPERSEDED` or `OPERATION_NOT_UNDOABLE` spends its challenge, and so does a revert refused after the start. The page starts again, which is one call and one prompt. `StartRevert` makes every refusal the revert's own read makes — a conflict, an empty revert, a moved head — before it issues one, so those cost no touch at all.
7. **No new error reason.** A stale challenge is `PASSKEY_ASSERTION_INVALID` with `check` `challenge` and one of five messages, as `VerifyDevice` answers a stale one, and the page shows them as it shows the daemon's other refusals.

API revision 72 adds `OperationService.StartUndo`, `ChangeService.StartRevert`, `UndoOperationRequest.challenge` and `RevertChangeRequest.challenge`; the database becomes schema 42 (`0052_web_touches`: the `web_touches` table, and an index on `landings(repo_id, operation_id)` for the group count `StartRevert` runs a second time).

Rejected:

- **The issued record in memory**, the recommendation of the brief: no migration and no write per touch, and a restart drops every pending challenge, which only refuses. Rejected because the record of what was issued and used would die with the process, which a stable origin makes matter, and the user wants it to outlive the process.
- **The derived challenge kept, with `Spent` made durable**: it closes nothing the per-run origin does not already close, and leaves freshness and session binding open.
- **One `IdentityService.StartTouch` with a `oneof`**: each start runs its own write's read, the operation's full id or the revert's plan, which lives in its own service.
- **A server nonce in the challenge but no table**: a nonce without a record cannot be recognized again, so any nonce would do.
- **Making the attempt with the wrong page leave the row unspent**: a person who touched at the wrong page is refused either way, and unspending would let a look-alike page try until it guessed right.

## Consequences

- The round trip before the prompt is unchanged in count: `StartUndo` and `StartRevert` replace the page's `ListPasskeys`, and the page no longer derives a challenge. A start is one transaction (the sweep, the caps, one insert) and a take is one `UPDATE`; each is one WAL commit.
- A synced passkey undoes the same operation from the web again after its undo was undone, because each start is a new challenge. "Undoing it again is the terminal's" no longer holds, and ADR 0107's amendment says so.
- On the local page the per-run origin already refused a touch across a restart; the table's restart guarantee matters for a stable origin, a paired device once undo is allowed there, and as defence in depth.
- A page that starts a challenge and never touches it leaves a row for at most an hour past its two minutes, and at most 1,024 rows exist at all. A page in a loop costs a start, one write, and pushes out its own oldest challenge.
- A database reader or a backup holds the digest of a challenge, not the challenge, so it cannot be sent.
- A repository's touches go with it (`reef repo forget`).

## Alternatives

- **A longer lifetime, or one per write kind.** Two minutes is what an approval and a device verification get, and the prompt ends with the challenge.
- **A second statement for the group count**, one for the landing's ids and one for each one's changes: the index serves the first, but the count is the thing that has to stay one read.
- **Trusting the planner with the index.** It reaches for `landings`' primary key by `repo_id` and filters `operation_id` and the outcome after, so the count states `INDEXED BY landings_by_operation` and a test pins the plan.
- **A `StartTouch` per pane.** Revert would have to read its plan twice, or start from a challenge whose refusals it had not made.
