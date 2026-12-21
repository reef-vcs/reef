section: Fixed

- One store's lockfile that is not a regular file in the workspace's working-copy commit (a symlink, directory, submodule, or conflict) no longer makes a daemon restart fall back to the workspace's mark for every store, and no longer makes a snapshot skip the check for every store (#626). That store alone is unverified; after a snapshot it sets `store-hash-mismatch` as a changed lockfile does, and the mark clears once the lockfile matches the store again. A commit or tree read failure still keeps today's fallback.
