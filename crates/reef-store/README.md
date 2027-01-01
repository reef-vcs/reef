# reef-store

The Reef store server (R4.02, ADR 0129): the `reef.store.v1` protocol over
Postgres and an S3-compatible bucket.

It is built in parts. `serve` answers `RepositoryService` (`GetStoreInfo`,
`CreateRepository`, `GetRepository`) and `ObjectService`'s uploads and
downloads (`CheckObjects`, `PutObjects`, `FetchObjects`, `FetchCommits`) over
TLS. `ConfirmObjects` and the other three services answer `UNIMPLEMENTED`. To run it on a network, read
[docs/store-server.md](../../docs/store-server.md): the limits on connections,
addresses and tokens, PROXY protocol, the ops port, what to alert on and how to
stop it. The crate also holds:

- the bucket client: five S3 operations signed with SigV4, with timeouts,
  retries and a bound on requests in flight;
- the schema and its migrations;
- the proof of which database owns a bucket prefix, and the ledger that keeps
  one position from being shown with two histories.

## Starting a store

With a Postgres database, an S3 bucket and a configuration (below):

```sh
reef-store --config store.toml init --create-kek
reef-store --config store.toml serve &
reef-store --config store.toml token create --scope admin --label first
reef-store --config store.toml pin
```

A client connects with the token as `authorization: Bearer`, and trusts the
server by the pin.

## Commands

`reef-store --config <file> <command>`, or the file in `REEF_STORE_CONFIG`:

- `serve` serves until SIGTERM or SIGINT. It then goes on accepting for
  `shutdown.drain`, gives the calls in flight `shutdown.grace`, and exits 0. It
  exits 1 by itself if one of its loops ends, since it could no longer keep its
  ownership or hear of a revoked token. It exits 2 for what has to be changed
  in the configuration, the keys or the bucket, else 1;
- `token create --scope read|write|admin --label <text> [--expires <duration>]`
  prints a token once; only a digest of its secret is kept. `token list` shows
  every token without it, and `token revoke <id>` ends one. A serving replica
  hears of both at once, and reads the tokens every 5 s besides. `token revoke`,
  `key rotate` and `key rewrap` also note what they did in the bucket, so that a
  restored database cannot take it back, and exit 1 where they could not
  ([docs/store-server.md](../../docs/store-server.md#what-a-restore-cannot-take-back)). A revoked
  token stops working within 30 s: a replica whose last good read of the tokens
  is over 18 s old refuses every call as `UNAVAILABLE`, `cause`
  `tokens_unread`, until it can read them. The one exception is a failover that
  leaves the old primary up, with no new connection to be had, as when the new
  one has no slot left: a replica can then read the old one over a pooled
  connection, and the token can work for about 53 s. A replica
  with a lease does not take them from a database that lacks the ownership
  record's last commit, as an old primary or a restored database does. Where a
  synchronous standby has stopped answering, `token revoke` waits for it and
  says so, and the token keeps working until then;
- `pin` prints the SPKI pin of the certificate `serve` presents. For a
  generated identity that is one `serve` has made;
- `health` asks the server on this machine, over its ops port, whether it is
  ready, and exits 0 or 1;
- `migrate` brings the database's schema up to date;
- `init [--create-kek]` makes a database and a bucket prefix into a store;
  run again after a failure, it finishes what is missing. `--create-kek` makes
  the key-encryption key (KEK) only for a store that has sealed nothing;
- `key rotate` retires the signing key and writes a new one, sealed under the
  KEK that opened the old one. It refuses unless the KEKs here open the current
  key. `--lost-kek` is for a KEK that is gone for good: it retires the key
  unopened and seals the new one under the first KEK. It also deletes a
  generated TLS identity whose KEK is not listed, printing the pin that goes
  with it: the next `serve` makes a new one, which every client has to pin
  again;
- `key rewrap` reseals every signing key and the TLS identity under the first
  KEK, which every replica must already list. It names each retired key it
  cannot open, moves the rest, and exits 2. For a KEK that leaked, list the new
  one first on every replica, run `key rewrap`, then `key rotate`: the other
  order puts the new signing key under the leaked KEK.

Logs go to stderr. `REEF_LOG` is the filter and `REEF_LOG_FORMAT` the format,
`auto`, `pretty` or `json`.

## Configuration

A whole configuration, for a database and a bucket on this machine:

```toml
[listen]
address = "127.0.0.1:7470"   # default: 0.0.0.0:7470

[database]
url = "postgresql://reef@localhost/reef"   # no password in it
password_file = "db-password"
tls = "disable"              # loopback only; "require", the default, verifies the server

[bucket]
endpoint = "http://127.0.0.1:7070"   # https:// anywhere but loopback
name = "reef-store"                  # an existing bucket
access_key_id_file = "s3-access-key-id"
secret_access_key_file = "s3-secret-access-key"

[signing]
kek_files = ["kek"]          # `init --create-kek` makes the first
```

Secrets are only ever files: write the database password and the two S3 keys
into theirs, mode 0600, and keep the KEK apart from the database's backups.
Relative paths are read from the directory the command runs in.

What else may be set, with its default:

```toml
[listen]
trusted_proxies = []         # load balancers that send PROXY protocol v2, by exact address
max_connections = 4096
max_connections_per_address = 256

[ops]
address = "127.0.0.1:9464"   # health, readiness and metrics
tls = false                  # true: required off loopback

[tls]                        # with neither file, the store makes an identity and keeps it sealed
# cert_file = "cert.pem"     # read again when the files change
# key_file = "key.pem"
generated_names = []         # besides localhost and 127.0.0.1; the same on every replica

[database]
max_connections = 32
migrate_on_start = true      # false: `serve` refuses a database that lacks a migration
plaintext_ok = false         # true: tls = "disable" to another machine
# ca_file = "db-ca.pem"      # in place of the system's roots

[bucket]
region = "us-east-1"
prefix = ""                  # one bucket can hold several stores
# instance = "s3:443"        # default: the endpoint's host:port
path_style = true            # false: name.endpoint/key
plaintext_ok = false         # true: http:// to another machine
# ca_file = "s3-ca.pem"

[shutdown]
drain = "5s"
grace = "20s"

[quota]                      # per repository, of what no ref reaches
unanchored_objects = 4000000
unanchored_bytes = 17179869184
unanchored_edge_bytes = 268435456
partial_bytes = 1073741824   # received parts of objects over 1 MiB

[ownership]
# instance = "production"    # default: database.url's host:port/dbname
# system_identifier = 0      # only where pg_control_system() is revoked
```

A call has 30 s, and a TLS handshake 10 s.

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

A replica takes up to `database.max_connections` pooled connections and four
of its own: for its lock, for its notices, for reading its tokens and for its
readiness. So three replicas at the default want up to 108, more than the 97 that Postgres's
default `max_connections` leaves an ordinary role: raise it, or lower
`database.max_connections`.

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
beats on the new one. That replica reads its tokens there too, so a token
revoked on the new primary goes on working on it until the record moves on the
new one, and without a limit while it has no lease. It is refused its writes,
and each write it gives up there stays a server process until the old primary
is stopped.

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
names its database and where it lies, `{address}/{name}/{prefix}`, the address
being `bucket.instance` or the endpoint's `host:port`, so that a copy of the
store's files is not written as the store
([docs/store-server.md](../../docs/store-server.md#one-bucket-one-name)). It reads the record
every 5 s, and each answer is good for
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
