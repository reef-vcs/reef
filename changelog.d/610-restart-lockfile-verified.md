section: Fixed

- After a daemon restart, each mounted store is verified against its own lockfile in the workspace's working-copy commit: a changed lockfile stays unverified when the workspace's mark is another one such as `store-missing`, and a matching store stays verified under `store-hash-mismatch` (#610).
