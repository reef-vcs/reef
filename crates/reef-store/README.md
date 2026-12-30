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

Logs go to stderr. `REEF_LOG` is the filter and `REEF_LOG_FORMAT` the format,
`auto`, `pretty` or `json`.

## The database

Every command and replica connects only to a server that accepts writes. A
standby is refused, and so is a primary with `default_transaction_read_only`
on, as some services set it when a disk fills: it then serves nothing, reads
included.

The role needs no superuser or replication privilege. It needs:

- `CONNECT` on its database;
- `USAGE` and `CREATE` on the schema its tables go in (`public` unless its
  `search_path` says otherwise), and ownership of those tables, which a later
  migration needs to change them: a replica applies migrations as it starts.
  A login role that switches to that role with
  `ALTER ROLE … SET role` works;
- `EXECUTE` on `pg_control_system()`, which every role has unless it is
  revoked. Where it is, set `ownership.system_identifier`.

A replica holds session state: a lock it keeps between transactions. A
connection pooler in transaction mode is unsupported.

A failover needs synchronous replication, so that the new primary holds every
commit the old one acknowledged. Stop an old primary that still runs. A
`database.url` that names both servers, or a name that resolves to both, can
hold one replica on the old primary while another beats on the new one. The
replica left behind is refused its writes, and each write it gives up there
stays a server process until the old primary is stopped.

**Asynchronous replication with the old primary left up is not safe.** Both can
act as the owner for some seconds, and the ledger can then hold a position the
new primary never had. Stop the old primary first, before you promote the
standby.

**Never cancel a store's waiting `COMMIT`.** With synchronous replication a
commit waits until the standby has it. `pg_cancel_backend` ends that wait and
Postgres reports success, so the store would act on a write the standby may not
hold. To free such a session, end it with `pg_terminate_backend`, which leaves
the commit unanswered.

Emptying `synchronous_standby_names` and reloading, the usual way out of a lost
standby, reports success to every waiting commit at once. Replication is
asynchronous from then on, so let the old standby catch up before you promote
it.

ADR 0129's amendment, "What the fence assumes about the database", says what
the store checks itself.

## Ownership

A replica may write only while the bucket's ownership record, `meta/owner`,
names its database. It reads the record every 5 s, and each answer is good for
30 s from when it was asked for. The bucket, and anything in front of it, must
answer a GET with the latest object: `init` and each start refuse one that
answers with a replaced object.

## Tests

The tests under `tests/` that need Postgres or an S3 server skip without them.
`scripts/store-services.sh up` starts Postgres and an S3 server in containers,
and `up --native` starts them as local processes. Both write
`target/store-services.env`. Then run:

```sh
set -a && . target/store-services.env && set +a
cargo nextest run -p reef-store
```

One ledger test needs commits that wait for a standby, so it starts a Postgres
of its own: `PG_BIN`, or else `pg_config`, has to lead to `initdb`.

`tests/lease_pair.rs` runs the ownership rules against a real primary and
synchronous standby that it makes and removes itself, promotes the standby, and
keeps the old primary running. It takes some minutes, so it is ignored by
default. With the S3 server up, and `PG_BIN` naming the directory of `initdb`
and `pg_ctl`:

```sh
set -a && . target/store-services.env && set +a
PG_BIN=$(pg_config --bindir) cargo nextest run -p reef-store --test lease_pair --run-ignored only
```
