# Undo

`reef undo <op>` reverts exactly one operation, as `jj op revert` does: what it created is abandoned or rewritten back, what it hid comes back, and the bookmarks and working copies it moved go back. Later operations stay. It records a new operation of kind `undo`, whose `reef.undo` attribute names who undid it and on whose authority.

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

An undo rebases a change that was built on a commit the operation made, as an amend of the change below would: the change keeps its id and its own diff, and its workspace follows with its edits (ADR 0031, ADR 0039). R3.26's second pull request lists each such change in the response and refuses more than 256 before anything is written; this pull request returns none.

With R3.26's second pull request, a rebased change's owner other than the undoer gets an `undone_operation` conflict naming the undone operation, the undo and both commits, an assignment to solve it, and, if it was proposed, an instruction. Its proposal is not carried and cannot land until its owner proposes it again. An undo of the undo clears the mark, and so does abandoning the change.

Until that pull request lands, an undo lists no dependent and marks none.

A change the undone operation itself rebased comes back exactly. One its owner wrote since is still `OPERATION_SUPERSEDED`.

## Reading who did what

`reef op show -o json <op>` prints each operation's `reef.undo` attribute: `{"format":1,"actor":"human"|"agent","scope":"own"|"person"}`. An undone transition records the actor too, so `reef proposal show` says who took a proposal back.
