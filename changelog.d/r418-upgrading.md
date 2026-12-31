section: Upgrading

- `reef-store token revoke`, `key rotate` and `key rewrap` now need the bucket and its credential, and exit 1 where the note in the bucket could not be written; the change is in the database all the same. Run from a host that reaches the database by another address than the replicas do, they exit 1 until that host's `ownership.instance` is the replicas' (R4.18).
- The ownership record now names its bucket. Replicas that reach one bucket by different addresses need the same `bucket.instance`, or all but the first are refused. Upgrade every replica: an older one drops the name from the record as long as it runs (R4.18).
