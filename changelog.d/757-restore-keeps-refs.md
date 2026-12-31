section: Fixed

- `reef restore` over a colocated repository no longer removes the only name of a commit: what a branch, tag, other ref or `HEAD` named before, in the `.git` and in each submodule, is kept under `refs/reef/replaced/<time>/`, and `reef restore` says how to get it back. Its JSON lists them in `saved_refs`. Reflogs of submodules and linked worktrees are no longer replaced (#757).
