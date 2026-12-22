section: Fixed

- A failed write of the `store-hash-mismatch` mark after a snapshot is retried at the next snapshot, instead of leaving the workspace unmarked until its commit moves (#650).
