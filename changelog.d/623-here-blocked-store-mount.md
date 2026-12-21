section: Fixed

- `reef here` names the file or symlink blocking a built store's mount and leaves that store out of its `reef ws move` advice, so following the advice no longer loops on a move that cannot mount the store; `reef ws inspect` names the blocking path instead of only `(not mounted, built)` (#623).
