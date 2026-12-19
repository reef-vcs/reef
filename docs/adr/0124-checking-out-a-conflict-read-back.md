# 0124. Checking out a conflict read back

- Status: accepted
- Date: 2026-12-19
- Ticket: [#571](https://github.com/reef-vcs/reef/issues/571)
- Amends: [0123](0123-reading-back-a-conflicted-check-out-whose-state-was-not-saved.md) (the reset, and the two limits it forced)

## Context

[0123](0123-reading-back-a-conflicted-check-out-whose-state-was-not-saved.md) reads the markers of a conflicted check-out back when its working-copy state was not saved. A rewrite or a divergence then reset jj's working-copy state to the committed tree (`LockedWorkingCopy::reset`), which writes no file. A reset has two faults:

- It records no marker length for a conflict. The next scan parses with jj's shortest markers, so 0123 read back only a conflict written with those.
- It replaces the file state at every path where the committed tree differs from the scanned one. Two trees of different arity spell one conflict with different terms, so a conflict the working copy already held lost its marker length too. A saved conflict written with long markers, whose sides hold a line of 7 or more `-` or `+`, then read as text one snapshot later. 0123 therefore read nothing back when the working copy held a conflict of its own, and the unsaved check-out's markers stayed text in that case.

Two more gaps sat in the same code. The adopt arm called jj's check-out right after the scan, with no check: it wrote the files read back again, and an edit that landed after the scan read a file was overwritten with the markers. And a carried snapshot that read a conflict back stored the tree it read back, not the tree it scanned, as the base for the next merge when its check-out fails. A later write that resolved the conflict then met the markers on disk as an edit against that base, and the path became a nested conflict.

## Decision

jj's check-out records each conflict's marker length (`materialized_conflict_data`). A snapshot that read a conflict back and is not carried checks its commit out in `PendingSnapshot::finish`, before it saves the working-copy state, in place of the reset. This holds for the adopt arms too, which no longer check out in `begin_snapshot` after a read-back. The commit is the workspace's working-copy commit at the operation `finish` saves at: the view commit for an adopt, the new commit for a rewrite or a divergence. A carried snapshot checks its commit out as before ([0039](0039-carrying-edits-through-a-write.md)).

The check-out writes files that already hold the same content: each file read back, and each file of a conflict the scan read when the commit's tree has another arity or other labels. It runs only when none of them changed on disk since the scan:

- A file read back must hold, byte for byte, what the scan read.
- A file the scan read as a conflict is compared by its stamp, taken just after the scan, as [0039](0039-carrying-edits-through-a-write.md)'s carried check-out does. A conflict cannot be compared with a file's bytes.

A file that changed fails `finish` with `ChangedAfterScan`. Nothing is checked out and the state is not saved, so the next snapshot scans again and records the edit.

With the marker length recorded, both limits go: a conflict written with markers of any length is read back, and the read-back runs beside a conflict the working copy already holds, saved or scanned.

A carried snapshot's plan stores the tree the scan read (`SnapshotPlan::carried`), not the tree read back.

## Consequences

- A conflicted check-out whose state was not saved keeps its conflict beside another conflict, and so does the other conflict, whichever is written with long markers.
- The snapshot that recovers writes the conflicted files again. The content is the same unless the commit's labels differ from the ones on disk, or the workspace edited a conflict it already held: jj then writes that conflict in its own form, with the edit. `PendingSnapshot::updated_files` stays zero for an adopt after a read-back, because `finish` does the check-out.
- A snapshot that reads a conflict back can now fail with `ChangedAfterScan` after its commit and its row are written. The working copy stays stale, as after any failed save, and the next snapshot recovers the same way.
- An edit of a conflicted file between the scan and its stamp is still missed, as in [0039](0039-carrying-edits-through-a-write.md). So is any edit between the comparison and jj's write of that file.
- An adopt whose merge is the view commit's tree, after a read-back, still writes the files the rewrite changed with no check, as that arm always has.
- A plan that read a conflict back and is then merged onto an ancestor's rebase (`onto_moved`) still stores the tree read back as its base. If that check-out fails and a later write resolves the conflict, the path becomes a nested conflict ([#574](https://github.com/reef-vcs/reef/issues/574)).

## Alternatives considered

**Reset, then restore the marker lengths.** jj-lib has no public way to set a file state's conflict data. Writing the tree-state file by hand would tie Reef to its format.

**Stamp every file the check-out writes, as the carried check-out does.** An adopt checks out right after the scan, so a stamp taken there is compared at once and guards nothing. Comparing a read-back file with the bytes the scan read covers the time from the scan's read of the file to the check-out.

**Keep the adopt's check-out in `begin_snapshot`, with the comparison before it.** It gives the same guard for the files read back, but a stamp on a conflicted file is then useless, and no caller can act between the scan and the check-out, so no test can either.
