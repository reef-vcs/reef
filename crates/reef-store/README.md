# reef-store

The Reef store server (R4.02, ADR 0129): the `reef.store.v1` protocol over
Postgres and an S3-compatible bucket.

It is built in parts, and it is not a server yet. The crate holds the bucket
client (five S3 operations signed with SigV4, with timeouts, retries and a
bound on requests in flight), the configuration it reads, and the clocks.

## Tests

The tests under `tests/` that need an S3 server skip without one.
`scripts/store-services.sh up` starts Postgres and an S3 server in containers,
and `up --native` starts them as local processes. Both write
`target/store-services.env`. Then run:

```sh
set -a && . target/store-services.env && set +a
cargo nextest run -p reef-store
```
