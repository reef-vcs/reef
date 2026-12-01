# 0104. The conflict view: one page over R3.25's read, and a person's conflict writes through the web listener

- Status: accepted
- Date: 2026-11-30
- Ticket: R3.35

## Context

The design's human interface has one sentence for conflicts: "Base and both sides with provenance, resolver status, tier, attempts, and manual takeover." Every fact it names has been in the API since R3.25 (the conflict object, its terms and hunks), R3.27 (assignments, the queue) and R3.28 (tiers, attempts, `BLOCKED`, `allow`). The web UI showed none of it: the inbox listed an unowned or blocked conflict with a `reef` command line, and an assigned or queued conflict had no page at all. The first real conflict on Reef's own repository could be handled only at a terminal on the laptop (#375).

The web listener served READ RPCs and an allowlist of writes that did not include `AssignConflict` or `ReleaseConflict`, and assignment events recorded no web UI session, so a person's action from a page could not be audited as R3.31's were.

## Decision

**No new read RPC.** The page composes reads the web listener already serves: `GetConflictAssignment` (its events, 1,000 a request), `GetConflict` (`skip_snapshot`, 20 files with hunks), `ListComments` (help requests about the assignment) and `ExplainChanges` (instruction text, only when the conflict id changes). A composing RPC would fix the page's layout in the API, as ADR 0100 said of the pipeline. A closed conflict is read at its last conflicted commit (`assignment.commit_id`), so a resolution keeps its sides on screen for the reviewer.

**Reads never snapshot.** A conflicted change is usually a live workspace's `@`, and a read that snapshotted it would record an operation that asks the page to read again. The page sets `skip_snapshot` on `GetConflict`, and the tab on `ListChanges`.

**One page, read live.** `/repos/<repo>/conflicts/<change>` reads on operations about its change (its commits, its assignment events, its comments) and on undo, one read in flight and at least 250 ms apart, with no poll and nothing in a hidden tab. It shows who resolves it (owner, queue place, tier with its source and error, attempts, go-ahead, open help requests with an answer box, history), each side and base with its source, attribution and provenance, and each conflicted file with every term's text per conflicted hunk. `?at=` shows the live-only notice, and a paired phone reads it without the buttons.

**Four writes, two allowlist rows, no passkey.** `AssignConflict` (take over, the go-ahead with more attempts, or queue an unowned conflict) is the `assign` rule: a person, at a named `expected_conflict_id`, naming no workspace and no priority. `ReleaseConflict` (give a takeover back) is the `give_back` rule: no workspace, and `crate::assign::release` checks that the caller took it. A leaked session URL can do these (S-334), but they route work and grant attempts, not evidence: landing a resolution still needs a person's sign-off, which through the web is a passkey touch (S-254, S-258). A passkey per write needs a new approval kind in R3.43's flow, which makes the ticket L. Assigning to a workspace, a priority, and abandoning a change stay on the CLI.

**The web UI session on assignment events.** Migration `0039_assignment_web_session` adds `by_web_session`, `Caller.web` carries it, and `ConflictAssignmentEvent.web` (API revision 56) returns it, as `0029_web_audit` does for transitions, comments and landings. The operation records it too; the event is kept with the assignment for 30 days after it closes, so it is the durable record S-253 asks for.

**A stale conflict is refused.** Every web `AssignConflict` carries `expected_conflict_id`, the conflict the page showed; the daemon brings the assignment up to date first and refuses another id with `CONFLICT_CHANGED`, and the page reads again (S-336).

**A Conflicts tab, on a computer only.** `/repos/<repo>/conflicts` lists the repository's open conflicts in the daemon's order, the resolver queue first, each with its state, queue place, owner, tier, attempts and files, linking its page. It reads `ListConflictAssignments` (every open state, up to 1,000) and one `ListChanges` with `skip_snapshot` for the first 200 descriptions, on `CONFLICT_ASSIGNMENT`, `UNDO` and `DESCRIBE` operations only. The tab sits after Landing and before Audit; the phone's row keeps its five tabs, and the inbox links the conflicts a person must act on there. The design's "conflict queue" has no other page, and assigned or queued conflicts are not in the inbox.

**Everything agent-written is text.** Descriptions, labels, agent names, hunk text, help requests, notes and instruction comments render through React behind Preact's API, never as HTML, under the strict CSP. A `LABEL` or `NONE` side says nothing checked it and shows the label as text (S-335).

## Consequences

- The page copies no descriptor it did not already have except the conflict service client; `conflicts.proto`, `assignments.proto`, `comments.proto` and `history.proto` were in the bundle.
- An agent's frequent snapshots of the conflicted change each ask a read of up to 2 MiB of hunks. Pacing keeps it to one in flight and 250 ms apart. If a large conflict makes this costly, read hunks only for open `<details>` in a follow-up, never by dropping `skip_snapshot`.
- `ExplainChanges` explains a change's visible commit, so an instruction declared only on an older commit may say "Text not in Reef" though the comment exists. The page shows only an exact hash match, so it is never wrong, only sometimes silent.
- A takeover the page cannot finish: the person needs a workspace on the change, and the page gives `reef ws create --change`. Creating workspaces through the web stays refused.
- Schema grows by one migration (`0039_assignment_web_session`, one column), API revision by one, and the threat model by S-334 to S-337.
- The bundle is 551,497 bytes, 24,810 over the 526,687 it measured before this ticket and 6,378 over the ticket's 18 KiB allowance, with 62,903 bytes of the 600 KiB hard budget left. The user kept the tab over the allowance (2026-12-01); the brief's fallback had been to drop it. The page's own modules are about 18,350 bytes, and the conflict client schema, the API field's descriptor, the tab and the route and link glue make up the rest.

## Alternatives

- **A passkey touch per write** (decision 1's alternative): R3.43's approvals bind a sign-off statement, so this needs a new approval kind and page; L.
- **Read-only now** (decision 1's alternative b): no daemon change, no migration, no API revision; the page shows the command with Copy, and #375's conflict actions stay open.
- **A conflict RPC composing the page**: fixes the page's layout in the API.
- **Reading with a snapshot**: records an operation on every read, which asks the page to read again.
- **No Conflicts tab** (decision 3's alternative a), to stay inside the ticket's 18 KiB allowance: the resolver queue would have no page, and assigned or queued conflicts are not in the inbox.
- **History oldest first**: `GetConflictAssignment` lists oldest first; the page reverses one page of at most 1,000 events.
