# 0123. Reading back a conflicted check-out whose state was not saved

- Status: accepted
- Date: 2026-12-18
- Ticket: [#92](https://github.com/reef-vcs/reef/issues/92)
- Amends: [0039](0039-carrying-edits-through-a-write.md) (a crash after the carried check-out), [0087](0087-adopting-only-what-came-from-the-last-snapshot.md) (decision 5)
- Amended by: [0124](0124-checking-out-a-conflict-read-back.md) (long markers and a working copy with a conflict of its own are read back too, by a check-out where the reset is not right; the adopt arm records in `finish`)

## Context

Two snapshot paths check a commit out on disk before they save the working-copy state: [0039](0039-carrying-edits-through-a-write.md)'s carried snapshot (commit, check out, row, save) and [0018](0018-snapshot-staleness-and-divergence.md)'s adopt arm (check out, save). When the state is not saved after the check-out (a crash, or a failed save on a full disk), the next snapshot finds the working copy stale and scans it.

jj writes a conflict to disk as a file with conflict markers, and its scan parses the markers back only at paths the saved state records as conflicted. The saved state is still the one from before the check-out, so the scan reads the markers as ordinary text. The snapshot then took one of the other arms with that text:

- A carried snapshot whose row had moved to its commit rewrote the commit with the marker text. The conflict was gone, `Change.conflict` was false, and nothing reported it.
- A carried snapshot that crashed before its row, or a clean workspace that adopted a conflicted commit, merged the marker text into the commit again, or diverged with it as one side.

Recognising only a disk that is exactly the commit with its conflicts written out is not enough: one edit to another file between the failed save and the next snapshot, which is likely for a workspace that was writing during a carry, brings the old behavior back.

## Decision

A stale snapshot whose working copy has no conflict of its own, neither in the scanned tree nor in the saved state, reads the scanned tree again as jj's scan would have read it with a saved state that recorded the view commit's conflicts (`reef_lib::jj::snapshot::reread`). At each path where the view commit has a file conflict and the scan read a file, the file is parsed for markers against that conflict by jj's own `conflicts::update_from_content`, with the marker length the check-out chooses (`choose_materialized_conflict_marker_len`). A file whose markers parse back to that conflict unchanged is what a check-out of the view commit wrote, and is read as that conflict. Any other file stays the text it is: markers the workspace edited, and markers of another commit's conflict, such as an older rebase the view commit has moved on from since its check-out. Only a conflict written with jj's shortest markers is read back, because the reset below records no marker length and the next scan parses with the shortest. Every other path keeps the scanned value. The arms of [0018](0018-snapshot-staleness-and-divergence.md), [0039](0039-carrying-edits-through-a-write.md) and [0087](0087-adopting-only-what-came-from-the-last-snapshot.md) then run on that tree:

- With no other edit it is the view commit's tree, and the third arm adopts the commit without writing an operation.
- A carried merge measures the edits at the paths read back from the view commit's value there, not from the commit the workspace was checked out from, since the check-out of the view commit wrote those files. Merging the conflict over the old base would nest it in itself.
- A rewrite or a divergence records the tree with the conflict. jj's locked working copy still holds the scanned tree, so before saving the state the snapshot resets it to the committed commit (`LockedWorkingCopy::reset`). The reset changes only the paths read back and writes no file. The next scan then parses their markers.

The order of the steps is unchanged. Saving the tree state right after the check-out, at the operation the working copy had before it, would also leave a state that knows the conflict. jj's locked working copy saves its tree state only when it saves the operation, so this needs a second load of the state and a second check-out. It would reverse R1.16's rule that the row is written before the state, and it would not recover a working copy already left in this state.

## Consequences

- A crash or a failed save after either check-out keeps the commit's conflict, with or without other edits since, unless the working copy already held a conflict (next item). When the row had moved, or no edit was made, the change keeps one commit. A crash before the row with other edits takes the fourth arm, as any crash between a commit and its row does, and the new commit keeps the conflict.
- When the working copy already holds a conflict, saved or scanned, nothing is read back, and the snapshot behaves as before this decision: the saved conflict is kept, and the unsaved check-out's markers read as text. The reset would record the committed tree, which has the view commit's arity, and spell the saved conflict with other terms. That clears its marker length, and a saved conflict written with long markers would then read as text one snapshot later. A check-out of the committed commit, guarded by stamps as the carried check-out is, would record each marker length and lift this limit ([#571](https://github.com/reef-vcs/reef/issues/571)).
- An edit of the markers, whether it resolves them or not, is the workspace's own and stays text, as before. So do the markers of an older conflict when the view commit moved again before the next snapshot (a second rebase). Those take the other arms as before this decision: the change keeps the conflict as text in a merge, or diverges, and nothing is dropped.
- A file the workspace writes at a path conflicted in the view commit, holding exactly that conflict's markers, reads as the conflict while the working copy is stale. That loses nothing: it is the same conflict.
- A conflict whose sides contain lines that look like markers is written with longer markers and is not read back, so its check-out whose state was not saved takes the other arms as before.
- A conflict that is not a file conflict (a file against a symlink or a directory) is written as a description of the conflict, which has no markers to parse. Such a check-out whose state was not saved still takes the other arms with the description as text.
- The reading back runs only on stale snapshots whose view commit has a conflict. It reads and parses each conflicted file the scan read as a file.
