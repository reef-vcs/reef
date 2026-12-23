# 0124. Checking out a conflict read back

- Status: accepted
- Date: 2026-12-19
- Ticket: [#571](https://github.com/reef-vcs/reef/issues/571)
- Amends: [0123](0123-reading-back-a-conflicted-check-out-whose-state-was-not-saved.md) (the two limits its reset forced, and the adopt arm's check-out)

## Context

[0123](0123-reading-back-a-conflicted-check-out-whose-state-was-not-saved.md) reads the markers of a conflicted check-out back when its working-copy state was not saved. A rewrite or a divergence then resets jj's working-copy state to the committed tree (`LockedWorkingCopy::reset`), which writes no file. A reset is right only in some cases:

- It records no marker length for a conflict. The next scan parses with jj's shortest markers, so 0123 read back only a conflict written with those.
- It replaces the file state at every path where the committed tree differs from the scanned one. Two trees of different arity spell one conflict with different terms, so a conflict the working copy already held lost its marker length too. A saved conflict written with long markers, whose sides hold a line of 7 or more `-` or `+`, then read as text one snapshot later. 0123 therefore read nothing back when the working copy held a conflict of its own, and the unsaved check-out's markers stayed text in that case.

The adopt arm had a gap of its own. It called jj's check-out right after the scan, with no check. The check-out wrote the files read back again, and an edit that landed after the scan read a file was overwritten with the markers.

## Decision

A snapshot that read a conflict back and is not carried records it in `PendingSnapshot::finish`, before it saves the working-copy state, in one of two ways. The commit is the workspace's working-copy commit at the operation `finish` saves at: the view commit for an adopt, the new commit for a rewrite or a divergence. The adopt arms no longer check out in `begin_snapshot` after a read-back. A carried snapshot checks its commit out as before ([0039](0039-carrying-edits-through-a-write.md)).

**A reset to the commit**, where 0123 already read back and the reset is right: each conflict read back is written with jj's shortest markers, the working copy holds no conflict of its own, saved or scanned, and the commit's tree is the tree read back. This is 0123's reset for a rewrite or a divergence, and it now serves the adopt of a commit whose tree is the one read back too. It writes no file, so an edit that lands after the scan is kept, and the next scan parses it against the conflict.

**A check-out of the commit** in every other case: long markers, a working copy with a conflict of its own, and an adopt whose merge is the view commit's tree with other files to write. jj's check-out records each conflict's marker length (`materialized_conflict_data`), which lifts both limits. It writes files that already hold the same content: each file read back, and each file of a conflict the scan read when the commit's tree has another arity or other labels. So it runs only when none of them changed on disk since the scan:

- A file read back must hold, byte for byte, what the scan read.
- A file the scan read as a conflict is compared by its stamp, taken in `begin_snapshot` once the scan's arm is decided, as [0039](0039-carrying-edits-through-a-write.md)'s carried check-out does. A conflict cannot be compared with a file's bytes.

A file that changed fails `finish` with `ChangedAfterScan`. Nothing is checked out and the state is not saved.

## Consequences

- A conflicted check-out whose state was not saved keeps its conflict beside another conflict, and so does the other conflict, whichever is written with long markers. A conflict written with long markers and no other beside it is read back too.
- Where 0123 already read back, a rewrite and a divergence behave as before, and an adopt of a commit whose tree is the one read back no longer writes a file. An adopt whose merge is the view commit's tree, after a later write, has that write's files to put on disk: it checked out in `begin_snapshot` and now checks out in `finish`, with the comparison above. An edit of a read-back file that landed between its scan and that check-out was overwritten. It is now kept, and fails the snapshot as the next item says.
- In the other cases the snapshot that recovers writes the conflicted files again. The content is the same unless the commit's labels differ from the ones on disk, or the workspace edited a conflict it already held: jj then writes that conflict in its own form, with the edit. jj's write of a file is not atomic, so a crash during it can leave a conflicted file short. Its content is the commit's.
- In those cases a snapshot can fail with `ChangedAfterScan` after its commit and its row are written. The working copy stays stale, as after any failed save, and the next snapshot scans again. An edit of a file the scan read as a conflict is then parsed into that conflict. An edit of a file read back is the workspace's own and stays text, as 0123 says of any edit of the markers: when it leaves markers in the file, the change loses that conflict and keeps the text. A reset would keep the conflict but cannot record its marker length.
- `PendingSnapshot::updated_files` is zero for an adopt after a read-back, because `finish` updates the working copy.
- An edit of a conflicted file between the scan and its stamp is still missed by the check-out, as in [0039](0039-carrying-edits-through-a-write.md). So is any edit between the comparison and jj's write of that file.
- An adopt whose merge is the view commit's tree still writes the files the rewrite changed with no check, as that arm always has. That includes a file where the rewrite brings a new conflict.
- A carried snapshot that read a conflict back stores the tree it read back as the base of its next merge when its check-out fails (`SnapshotPlan::carried`), as before. A resolution the workspace then makes on disk is taken. A resolution a later write makes meets the markers on disk as an edit, and the path becomes a nested conflict. Storing the scanned tree fixes the second and breaks the first. The base needs both trees ([#574](https://github.com/reef-vcs/reef/issues/574)).

## Alternatives considered

**A check-out in every case.** It needs one way to record, not two. But where 0123's reset is right, a check-out can fail on an edit that lands after the scan, and the next scan then reads an edit inside the markers as text. The reset keeps that edit in the conflict.

**Reset, then restore the marker lengths.** jj-lib has no public way to set a file state's conflict data. Writing the tree-state file by hand would tie Reef to its format.

**Stamp every file the check-out writes, as the carried check-out does.** An adopt checks out right after the scan, so a stamp taken there is compared at once and guards nothing. Comparing a read-back file with the bytes the scan read covers the time from the scan's read of the file to the check-out.

**Keep the adopt's check-out in `begin_snapshot`.** No caller can act between the scan and the check-out, so no test can either, and a stamp on a conflicted file is useless there.

## Amendment, 2026-12-23 (#583): a check-out gone wrong can leave a file missing; the adopt stamps its write's files

A crash during the check-out can leave a file *missing*, not only short, because jj 0.47 deletes the old file and then creates the new one. Since #576 that also applies to rewrites and divergences that main only reset, and to a saved conflict's own file.

In `PendingSnapshot::finish`'s `Record::CheckOut` arm, the check-out after an unsaved conflicted check-out also rewrites the files a later write changed. Right after the scan it now stamps the files and symlinks of the scanned tree that the check-out will overwrite or remove and that are not read back, and checks those stamps before the check-out, as [0039](0039-carrying-edits-through-a-write.md)'s carried check-out does. An edit of one that lands after the scan fails `finish` with `ChangedAfterScan` and stays on disk; the next snapshot takes it. Read-back files keep the byte comparison. A submodule or any other path that cannot be stamped gets no stamp and does not make the snapshot fail. The gap between the scan and the stamps is the one [0039](0039-carrying-edits-through-a-write.md) already accepts. This replaces the consequence that an adopt whose merge is the view commit's tree writes the files the rewrite changed with no check. The alternatives' rejection of stamping because an adopt checks out right after the scan no longer holds since #576 moved the check-out to `finish`, which is why this amendment stamps its files.

## Amendment, 2026-12-23 (#574): a failed carried check-out keeps both trees

A carried snapshot that read a conflict back and whose check-out failed left the next merge with one base, the tree it read back (`SnapshotPlan::carried`, then `Unfinished.disk`). A resolution the workspace made on disk was taken; a resolution a later write made met the markers on disk as an edit and became a nested conflict. The consequence above that says so is superseded.

`Unfinished` now keeps the tree the failed snapshot scanned on disk before the read-back (`scanned`) beside the read-back tree (`disk`), and `SnapshotPlan.scanned` carries it through `onto_moved` to the daemon's `Pipeline::check_out_carried`, which builds `Unfinished`. A later carried snapshot over that `Unfinished` uses both trees at each path where `disk` differs from `scanned` (a path the failed snapshot read back):

- The file on disk is unchanged since that scan (the new scan matches `scanned`): the disk still holds the conflict as markers, so the base at that path is the new scan's value and base and disk agree. A resolution a later write makes is taken, and the snapshot adopts the write's commit when its merge equals it.
- The file changed on disk: the workspace edited the conflict, so the read-back value stays as the base and the resolution made on disk is taken, as before.

At every other path the base is the read-back tree, as before. A path the failed snapshot did not read back has `disk` equal to `scanned` and takes the same base.
