section: Fixed

- One store's lockfile that is not a regular file in the workspace's working-copy commit (a symlink, directory, submodule, or conflict) no longer makes a daemon restart or a snapshot fall back to the workspace's mark for every store (#626). That store alone is unverified; after a snapshot it sets `store-hash-mismatch` as a changed lockfile does, and the mark clears once the lockfile is a regular file again. A lockfile that cannot be read still falls back as before.
