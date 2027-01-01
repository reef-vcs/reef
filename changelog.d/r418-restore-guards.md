section: Security

- `reef-store token revoke` and `key rotate` now also note what they did in the bucket, and `serve` refuses a token noted there, so that restoring the database to an earlier moment does not bring a revoked token back (R4.18).
- A `reef-store` replica pointed at a copy of the store's files no longer writes there: `serve` exits 2 (R4.18).
