# 0110. Agent-scoped undo

- Status: accepted
- Date: 2026-12-05
- Ticket: R3.26

## Context

The design says undo is "scoped to the operations an agent performed on its own changes", and that undoing an operation another change built on "does not rewrite that change silently". Neither held: `UndoOperation` checked no ownership, so any `write` token undid any operation naming any workspace (S-39), and `revert_operation` merged the views back and rebased every descendant, so a change built on what was undone lost the undone operation's lines with nothing telling its owner.

What an operation records about who caused it is thin. `reef.agent` is self-declared and shared by every instance of a harness, so it cannot tell two agents apart. A workspace is leased to one process, and its provenance session (R3.04) carries the identity and the client session the harness declared, which R3.27 already follows from one workspace to the next. The web listener's undo already needed a passkey touch over the operation (R3.47); the socket and the remote listener needed no approval.

On the socket every caller is the same user (ADR 0027), so a scope rule there prevents mistakes, not a same-uid process. Through a token it can be enforced.

## Decision

**An operation belongs to the workspace it was recorded for, the token that recorded it, or a person; never to an agent name.** The owner is read from the operation's attributes in this order: `reef.web-session` makes it a person's; `reef.remote-token` makes it that token's (and the workspace, when one is recorded); otherwise the Reef workspace `oplog::classify` finds makes it that workspace's; otherwise nobody owns it (another jj client, the daemon's own bookkeeping such as a carry, or a write that named no workspace). An agent undoes operations recorded for the workspace it names, and for another workspace of the same identity with the same non-empty declared client session: the same agent in its next `reef ws run`. A token undoes operations it recorded, or that were recorded for a workspace it created, naming only its own workspace. A person undoes anything.

**A person's undo is the approval for a foreign one.** Through the web UI that is R3.47's Undo with one passkey touch; at a terminal it is `reef undo` by a person, which needed no touch before and does not now. There is no `[undo]` policy rule and no new approval flow: a CEL rule over self-declared socket names would look stronger than it is. An agent that is refused asks a person with R3.32's help request, which the refusal's `next` builds.

**On the socket the scope is advisory; through a token it is enforced.** A socket call is a person's when it comes through the web listener, declares `HUMAN`, or declares nothing and sends no `reef-agent` (R3.21's rule, now one function, `lifecycle::person_caller`). A remote call is its token's whatever it declares. So a same-uid process that declares a person passes, as it does for every other write (ADR 0027); a leaked or misused write token no longer undoes anyone's operation (S-367).

**Every undo records `reef.undo`.** The operation the daemon writes carries a compact JSON attribute, format 1: `{"format":1,"actor":"human"|"agent","scope":"own"|"person"}`. It is the log's record of who undid what and on whose authority, and `reef op show -o json` prints it.

**A dependent of an undo is rebased as an amend of the change below, and marked.** A change the undo's rebase moved, which the undone operation did not write and whose commit was not empty, keeps its change id and its own diff, its workspace follows with its edits (ADR 0031, ADR 0039), and it carries jj's conflict where it no longer applies. Its owner other than the undoer is recorded in `reef.sqlite3` from the undo's `reef.undo` attribute with R3.09's pending pattern, and reads a derived `undone_operation` conflict, an assignment of kind `undone`, and an instruction if it was proposed; R3.11's carry does not carry it, so its proposal reads amended and cannot land until its owner proposes it again. Every dependent is listed in the response, and more than 256 refuses the undo before anything is written. A change the undone operation rebased itself comes back exactly, as today.

**The record is one table pair, and the mark ends when its owner proposes again.** Schema 37 (`0044_undo_records.sql`) holds `undo_records`, the daemon's record of each undo: a pending row written before the undo's operation, whose `reef.undo` attribute carries its id, committed with the operation's id after and confirmed at the next start if the daemon stopped between, as R3.09's transitions are. `undo_dependents` holds one row per marked change, open until its owner proposes the change again, the undo is undone (`redone`), the change is abandoned, or GC closes and deletes it. The close on a proposal happens in the same SQLite transaction as the transition. A row's mark is derived on every read (R3.11's `missing_dependency` precedent), never stored as a conflict. An instruction to the session that proposed the dependent is a fixed template over ids only. The assignment is the owner's like any conflict's, tierless and without an attempt cap, as a missing dependency's is.

**A change the undone operation rebased, which its owner wrote since, still refuses `OPERATION_SUPERSEDED`.** Undo stays exact or refused for what the operation itself wrote; the common case, a change built on the commit, is the one this ticket marks.

## Consequences

- API revision 64 adds `UndoOperationRequest.actor` (#244), `UndoOperationResponse.dependents`, `UndoneDependent`, `CONFLICT_KIND_UNDONE_OPERATION`, `Conflict.undone`, `UndoneOperation`, `Workspace.undone_operation`, and reason `OPERATION_NOT_OWNED`. No RPC or tool; schema 37 adds migration `0044_undo_records.sql`. The dependents' fields are filled.
- The mark is derived and the conflict object has no files and no sides, so it never counts against the conflict backpressure limit (ADR 0098) and policy sees no tree for it. `reef conflict list` puts an `undone_operation` conflict after the `missing_dependency` ones on a list's first page, at most 200; `reef here`, `reef status` and the workspace page say whose undo it was.
- A refused agent gets a hint and a `reef ask` as `next` over the socket, the CLI and MCP. Through the remote listener another token's operation is `OPERATION_NOT_OWNED`, replacing the lifecycle's `REMOTE_PROPOSAL_NOT_OWNED`; a token undoes a transition a socket call recorded for a workspace it created, because the scope rule is the single rule and the lifecycle's per-row token check is gone.
- An undone transition records the actor the caller resolved to, so `reef proposal show` says whether a person or an agent took a proposal back (#244).
- Agents lose undo they had: one at the registered root, or whose earlier workspace declared no client session, can no longer undo through Reef. The hint says to name the workspace, or to ask a person; `docs/undo.md` says the same.
- The owner's newest session, not the live one, decides a later workspace's claim, so an agent that released its workspace and came back with the same declared client session keeps the undo of a transition recorded for it, and of a describe or edit that did not rewrite the released workspace's own commit. A snapshot, or a describe or edit of `@`, is refused `OPERATION_SUPERSEDED` by jj, because releasing moved that working copy (a follow-up). The check is one operation read and at most three indexed database reads.
- On the socket the rule is not authentication (S-366): a process of the same user can declare a person, as ADR 0027 already accepts for every write.

Amends ADR 0031 (an undo is exact for what the operation wrote and moves dependents with a mark), ADR 0084 (an undo's dependents are not carried), and ADR 0107 (the web undo is also the approval of a foreign undo). The records' lifecycle is R3.09's pending pattern applied to an undo.

## Alternatives

- **The same workspace only**: simpler, but an agent that runs one command per `reef ws run` could never undo its earlier commands.
- **The declared agent name**: every instance of a harness shares it, so any Claude Code session could undo any other's operation.
- **A `[undo]` CEL rule for named identities' agents**: policy decides what lands, not who may write, and a rule over self-declared socket names would look stronger than it is.
- **An approval request the agent starts and a person touches**: a new approval kind and API, when the web Undo and the terminal already are a person's.
- **Holding the dependent in place**: jj cannot hide a commit a visible change sits on, so the undone change would be divergent, an undo of its only commit would remove nothing, and the API promises an undo never leaves a change divergent.
- **Refusing while anything is built on the operation**: safe but blocks the undoer, and the design asks for a mark, not a refusal.
- **A `reef conflict acknowledge` command**: a new RPC and MCP bytes for something the owner must do anyway to land the change.
