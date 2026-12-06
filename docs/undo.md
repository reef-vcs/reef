# Undo

`reef undo <op>` reverts exactly one operation, as `jj op revert` does: what it created is abandoned or rewritten back, what it hid comes back, and the bookmarks and working copies it moved go back. Later operations stay. It records a new operation of kind `undo`, whose `reef.undo` attribute names who undid it, on whose authority, the daemon's record of it (`und_…`) and the changes it rebased.

An operation that recorded lifecycle transitions is undone in the daemon's records instead: each transition still its change's latest is reverted by an inverse transition with cause `undo`, and undoing a first proposal returns the change to `draft`. Undo the later transitions first.

## What an undo never undoes

`OPERATION_NOT_UNDOABLE`, with nothing written:

- the root operation, and a merge of concurrent operations;
- an operation that adds or forgets a workspace (create, release), or moves one (move it back instead);
- an operation that changed git refs or git's `HEAD`;
- an operation that would take a landing back: it made a commit now in the history of `trunk()`'s bookmark, of a bookmark something landed or is queued to land on, or under a destination head a landing recorded (R3.47). Land a revert instead.

An operation something later changed again is `OPERATION_SUPERSEDED`: undo the later operations first, newest first. Comment events cannot be undone; cancel an instruction instead.

## Whose operations you may undo

A workspace's operations outlive it. The owner's newest session, ended included, follows the agent to its next workspace: a transition recorded for a released workspace undoes from that agent's later workspace with the same identity and declared client session, and so does a describe or edit that did not rewrite the released workspace's own commit. A snapshot, or a describe or edit of the released workspace's `@`, is refused `OPERATION_SUPERSEDED`, because releasing moved that working copy.

An operation belongs to whoever Reef recorded making it:

- a web UI session's, which is a person's;
- a remote token's, and the workspace it named;
- the Reef workspace whose call recorded it;
- or nobody's, when it is another jj client's, the daemon's own bookkeeping, or a write that named no workspace.

`reef.agent` is display text, shared by every instance of a harness, and never decides.

| You are | You may undo |
| --- | --- |
| a person (the web UI, or a terminal that declares `human` or names no agent) | any operation |
| an agent, naming a workspace | operations recorded for that workspace, or for another workspace of the same identity with the same declared client session (the same agent in a later `reef ws run`) |
| an agent, naming no workspace | nothing: name the workspace, or run the command in it |
| a remote `write` token | operations it recorded, or that were recorded for a workspace it created while the daemon still holds its row, naming only its own workspace |

Anything else is `PERMISSION_DENIED`, reason `OPERATION_NOT_OWNED`, with the operation's owner and, when a workspace owns it, the workspace it was recorded for. Through the socket this keeps agents from mistakes; it is not authentication, since a process of the same user can declare a person (ADR 0027). Through a remote token it is enforced.

## Undoing another agent's or a person's operation

Ask a person. An agent's refusal carries a `next` that is a help request (`reef ask --reason decision`), which the person answers in the inbox. A person undoes any operation from the web UI's Activity tab with one passkey touch, or with `reef undo` at a terminal; that undo is the approval.

## Changes built on what was undone

A **dependent** of an undo is a change the undo's rebase moved that the undone operation did not write, whose commit was not empty. The undo rebases it as an amend of the change below would: it keeps its id and its own diff, its workspace follows with its edits (ADR 0031, ADR 0039), and it carries jj's conflict where its diff no longer applies. `reef undo` lists every dependent, and marks those whose owner is not the undoer with an `undone_operation` conflict naming the undone operation, the undo, the change below and both commits; `reef conflict list` and `reef conflict show --kind undone_operation` read it, and `reef here`, `reef status` and the workspace's page say which operation was undone under it.

The mark waits for its owner:

- An assignment of kind `undone` goes to the change's owner, like a conflict's, with no tier and no attempt cap.
- If the change was proposed, an instruction tells the session that proposed it; R3.11's carry does not carry the proposal over the undo, so it reads `amended` and `reef land` refuses it `PROPOSAL_AMENDED` until its owner proposes it again. Any proposal by a caller other than the daemon clears the mark, in the same transaction that records it.
- An undo of the undo restores the dependent exactly and clears the mark (`redone`); abandoning the change clears it too, and GC deletes rows whose change is gone.

A change the undone operation itself rebased comes back exactly, and is not a dependent. One its owner wrote since is still `OPERATION_SUPERSEDED`. More than 256 dependents refuses the undo with `OPERATION_NOT_UNDOABLE`, "it would rebase more than 256 changes built on it", before anything is written.

The daemon keeps one record of each undo it writes (`undo_records`) and one row per marked change (`undo_dependents`), confirmed at the next start if the daemon stopped between the undo's operation and its record, and mapped through GC like the lifecycle's rows.

## Reading who did what

`reef op show -o json <op>` prints each operation's `reef.undo` attribute: `{"format":1,"actor":"human"|"agent","scope":"own"|"person","id":"und_…","dependents":[…]}`; the id and the dependents are present once the daemon has recorded them, and the dependents are omitted when there are none. An undone transition records the actor too, so `reef proposal show` says who took a proposal back.
