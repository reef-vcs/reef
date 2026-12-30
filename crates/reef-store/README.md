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
  revoked. Each read of the store's row asks it. Where it is revoked, set
  `ownership.system_identifier`: a database moved to another cluster under the
  same oid is then not told apart by it.

A replica holds session state: a lock it keeps between transactions. A
connection pooler in transaction mode is unsupported.

**To fail over, in this order:**

1. **Stop the old primary**, or cut it off from every client, standby and other
   reader of its log.
2. **Promote a standby that has every commit the old one acknowledged.** This
   needs synchronous replication. With a quorum, such as `ANY 1`, promote the
   standby that is furthest ahead. On each standby, with replay not paused, run
   `SELECT greatest(pg_last_wal_receive_lsn(), pg_last_wal_replay_lsn())` and
   compare the answers. The received position alone can name the wrong one: a
   standby that restarted after the old primary stopped reports it from the
   start of a WAL segment, behind what it holds.

One case may stop the old primary afterwards: a single synchronous standby that
is itself promoted, when nothing else that streams from the old primary matches
its `synchronous_standby_names`, `pg_receivewal` and `pg_recvlogical`
included. The old primary then has nothing to acknowledge its commits. In every
other case it goes on acknowledging: replicas can stay on it, and every write
they make there is lost when it is stopped. Under asynchronous replication two
databases can also act as the owner, and the ledger can then hold a position
the new primary never had.

In the exceptional case, a `database.url` that names both servers, or a name
that resolves to both, can hold one replica on the old primary while another
beats on the new one. The replica left behind is refused its writes, and each
write it gives up there stays a server process until the old primary is stopped.

**Never cancel a store's waiting `COMMIT`.** With synchronous replication a
commit waits until the standby has it. `pg_cancel_backend` ends that wait and
Postgres reports success, so the store would act on a write the standby may not
hold. To free such a session, end it with `pg_terminate_backend`, which leaves
the commit unanswered.

Emptying `synchronous_standby_names` and reloading is a way out of a lost
standby, never a step after a promotion: an old primary whose list is emptied
acknowledges everything again. It reports success to every waiting commit at
once, and replication is asynchronous from then on, so let the old standby catch
up before you promote it. Restarting a replica does not help with a lost
standby: the server processes it was waiting for stay, and it adds its own.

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

Some tests need what the shared server cannot be set to do, such as commits
that wait for a standby, and start a Postgres of their own: `PG_BIN`, or else
`pg_config`, has to lead to `initdb`.

`tests/lease_pair.rs` runs the ownership rules against a real primary and
synchronous standby that it makes and removes itself, promotes the standby, and
keeps the old primary running. It takes some minutes, so it is ignored by
default. With the S3 server up, and `PG_BIN` naming the directory of `initdb`
and `pg_ctl`:

```sh
set -a && . target/store-services.env && set +a
PG_BIN=$(pg_config --bindir) cargo nextest run -p reef-store --test lease_pair --run-ignored only
```
