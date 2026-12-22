section: Fixed

- After a daemon restart, a workspace whose last recorded commit has a lockfile other than its mounted store's is marked `store-hash-mismatch` at once, not at its first snapshot; a lockfile changed only on disk still waits for the first snapshot (#645).
