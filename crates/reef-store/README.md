# reef-store

The Reef store server (R4.02, ADR 0129): the `reef.store.v1` protocol over
Postgres and an S3-compatible bucket.

It is built in parts, and it does not serve the network yet. The crate holds:

- the bucket client: five S3 operations signed with SigV4, with timeouts,
  retries and a bound on requests in flight;
- the schema and its migrations;
- the proof of which database owns a bucket prefix, and the ledger that keeps
  one position from being shown with two histories;
- `CreateRepository`, `GetRepository` and `GetStoreInfo`, as calls on `Store`.

## Commands

`reef-store --config <file> <command>`, or the file in `REEF_STORE_CONFIG`:

- `migrate` brings the database's schema up to date;
- `init [--create-kek]` makes a database and a bucket prefix into a store;
  run again after a failure, it finishes what is missing. `--create-kek` makes
  the key-encryption key (KEK) only for a store that has sealed nothing;
- `key rotate` retires the signing key and writes a new one, sealed under the
  KEK that opened the old one. It refuses unless the KEKs here open the current
  key. `--lost-kek` is for a KEK that is gone for good: it retires the key
  unopened and seals the new one under the first KEK;
- `key rewrap` reseals every signing key under the first KEK, which every
  replica must already list. It names each retired key it cannot open, moves
  the rest, and exits 2.

Every command connects only to a server that accepts writes, never to a
standby.

Logs go to stderr. `REEF_LOG` is the filter and `REEF_LOG_FORMAT` the format,
`auto`, `pretty` or `json`.

## Tests

The tests under `tests/` that need Postgres or an S3 server skip without them.
`scripts/store-services.sh up` starts Postgres and an S3 server in containers,
and `up --native` starts them as local processes. Both write
`target/store-services.env`. Then run:

```sh
set -a && . target/store-services.env && set +a
cargo nextest run -p reef-store
```
