section: Fixed

- `reef here` gives `reef ws move` as `next` and names the `reef store build` commands a changed lockfile needs, not `ws inspect`, when a store mismatch is the only block at a step other than `resolve`/`ask`; on an overlay backend the move stays in the hint with the ignored-file warning and `next` is the step's; a lease in its grace outside `ws run` still keeps `ws inspect` (#646).
