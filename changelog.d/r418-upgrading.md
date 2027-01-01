section: Upgrading

- `reef-store token revoke`, `key rotate` and `key rewrap` now need the bucket and its credential, and exit 1 where the note in the bucket could not be written; the change is in the database all the same (R4.18).
- Upgrade the hosts that run `reef-store` commands as well as every replica: an older `token revoke` exits 0 and writes no note, so a restore before the next replica start brings the token back. A command's host needs the `ownership.instance` and `bucket.instance` that the replicas use, or it exits 1 (R4.18).
- A replica writes a note for each token the store ever revoked, while it serves. Until the log says `every revocation made before` a time `has its note`, which the owner says once after each start, a restore to before one of those revocations brings its token back (R4.18).
- The ownership record now names where its bucket is: the endpoint's `host:port`, the bucket's name and the prefix. Replicas that reach one bucket by different addresses need the same `bucket.instance`, which stands for the address alone, or all but the first are refused. An older replica drops the name from the record as long as it runs (R4.18).
