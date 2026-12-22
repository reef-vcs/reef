section: Fixed

- A failed write or clear of the `store-hash-mismatch` mark after a snapshot is retried at the next snapshot, instead of leaving the mark unchanged until the workspace's commit moves (#650).
