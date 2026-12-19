# 0123. Adopting a conflicted check-out whose state was not saved

- Status: accepted
- Date: 2026-12-18
- Ticket: [#92](https://github.com/reef-vcs/reef/issues/92)
- Amends: [0039](0039-carrying-edits-through-a-write.md) (a crash after the carried check-out), [0087](0087-adopting-only-what-came-from-the-last-snapshot.md) (decision 5)

## Context

Two snapshot paths check a commit out on disk before they save the working-copy state: [0039](0039-carrying-edits-through-a-write.md)'s carried snapshot (commit, check out, row, save) and [0018](0018-snapshot-staleness-and-divergence.md)'s adopt arm (check out, save). When the state is not saved after the check-out (a crash, or a failed save on a full disk), the next snapshot finds the working copy stale and scans it. If the files equal the view commit's tree, the third arm adopts the commit ([0087](0087-adopting-only-what-came-from-the-last-snapshot.md), decision 5).

That test fails for a conflicted commit. jj writes a conflict to disk as a file with conflict markers, and its scan parses the markers back only at paths the saved state records as conflicted. The saved state is still the one from before the check-out, so the scan reads the markers as ordinary text, and the scanned tree is not the commit's. The snapshot then took another arm:

- A carried snapshot whose row had moved to its commit rewrote the commit with the marker text. The conflict was gone, `Change.conflict` was false, and nothing reported it.
- A carried snapshot that crashed before its row, or a clean workspace that adopted a conflicted commit, merged the marker text into the commit again, or diverged with it as one side.

## Decision

The third arm also adopts when the scanned tree differs from the view commit's tree only at paths where that commit has a file conflict, and each file there parses back to that conflict. The test is jj's own: `jj_lib::conflicts::update_from_content`, with the marker length the check-out chooses (`choose_materialized_conflict_marker_len`), returns the conflict unchanged. That is what the scan would have read if the state had been saved. A path whose value differs in any other way fails the test, and the snapshot takes the other arms as before (`reef_lib::jj::snapshot::is_checked_out`).

The adoption checks the commit out over the scanned tree, which rewrites the conflicted files with the same contents and records them as conflicted, and saves the state. No operation is written, and the daemon moves the row to the commit, as for any adoption.

The order of the steps is unchanged. Saving the state before the row, with the operation the working copy had before the check-out, would also leave a state that knows the conflict. It would reverse R1.16's rule that the row is written before the state, and it would cover only the carried path, not the adopt arm.

## Consequences

- A crash or a failed save after either check-out keeps the commit's conflict. The next snapshot adopts the commit and records nothing.
- An edit of the marker text after the check-out that resolves or changes a conflict is the workspace's own: it fails the test and is recorded as before.
- A file the workspace writes with exactly the marker text of the view commit's conflict reads as that conflict, as it would with a saved state.
- A conflict that is not a file conflict (a file against a symlink or a directory) is written as a description of the conflict, which the test does not recognise. Such a check-out whose state was not saved still takes the other arms.
- The test reads each conflicted path's file from the store and parses it, only when the working copy is stale, its view commit has a conflict, and the trees differ.
