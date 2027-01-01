# The store server

`reef-store` serves the store protocol ([store-protocol.md](store-protocol.md)) over one TLS port, with Postgres for its metadata and an S3-compatible bucket. The decisions behind it are [ADR 0129](adr/0129-store-server.md).

It is built in parts. Today it answers `GetStoreInfo`, `CreateRepository`, `GetRepository`, `CheckObjects` and `PutObjects`. `FetchObjects`, `FetchCommits` and the other three services of the protocol answer `UNIMPLEMENTED`, so a store takes objects and gives none back yet.

This page is for the person who runs it: how to start it, what it limits, what to watch and how to stop it. The [crate's README](../crates/reef-store/README.md) has every command, every configuration key, what the database role needs, and how to fail over.

## Starting it

You need Postgres 16 or later, a bucket that supports conditional writes, and a configuration:

```toml
[listen]
address = "0.0.0.0:7470"                 # the default

[database]
url = "postgresql://reef@db.internal/reef"
password_file = "/etc/reef-store/db-password"

[bucket]
endpoint = "https://s3.internal"
name = "reef-store"                      # an existing bucket
access_key_id_file = "/etc/reef-store/s3-access-key-id"
secret_access_key_file = "/etc/reef-store/s3-secret-access-key"

[signing]
kek_files = ["/etc/reef-store/kek"]      # `init --create-kek` makes it

[tls]
generated_names = ["store.example.com"]  # or cert_file and key_file
```

```sh
reef-store --config store.toml init --create-kek
reef-store --config store.toml serve &   # or under your supervisor
reef-store --config store.toml token create --scope admin --label first
reef-store --config store.toml pin
reef-store --config store.toml health
```

A client sends the token as `authorization: Bearer` and trusts the server by the pin, or by your certificate authority with your own certificate. A token is 43 random characters, 256 bits, after its id. Guessing one cannot succeed at any rate.

`token create` prints a token once. `token revoke <id>` ends one: every replica refuses it within 30 s, and in one failover case about 53 s ([ADR 0129](adr/0129-store-server.md)'s amendments). Its connections are then closed about 30 s later, unless they show another token.

Each connection needs an open file. The server raises its own limit up to the hard limit. If that is still under `listen.max_connections` plus `database.max_connections` plus 256, it serves fewer connections, lets no address hold more than a quarter of them, and says so in a warning. It refuses to start where the limit leaves room for fewer than 16.

## Behind a load balancer

The limits below count by the client's address. A balancer that forwards TCP hides that address, so every client counts as the balancer. Have it send a PROXY protocol **version 2** header, and name it:

```toml
[listen]
trusted_proxies = ["10.0.0.5", "10.0.0.6"]
```

- List each balancer's exact address. Do not list a subnet's hosts or a pod network: anything on the list can claim to be any client. `0.0.0.0` and `::` match no balancer, and the store does not start with either.
- A connection from a listed address has to start with the header within 5 s, or it is closed. Version 1 is refused, which closes every connection from a balancer that sends it (HAProxy's `send-proxy`, AWS Classic ELB). With HAProxy, use `send-proxy-v2`.
- A header from any other address is not read. The connection is closed, because a header is no TLS.
- A balancer's health check that sends a `LOCAL` header is served as the balancer itself. A bare TCP check sends no header and is refused. Check `/readyz` on the ops port instead.

## Limits

Each replica applies these on its own.

| Limit | Who can reach it | What others see meanwhile | What frees it |
| --- | --- | --- | --- |
| **4,096 connections** (`listen.max_connections`) | 16 addresses or more together, or one token used from that many | Open connections work. New ones are closed before TLS. The server still reads its tokens, and the ops port answers. | A close. A connection with no live token closes after 30 s. |
| **256 connections per address** (`listen.max_connections_per_address`) | Anything at one address, such as every client behind one NAT | Other addresses are not affected. That address's open connections work, and its new ones are closed. | The same |
| **256 handshakes at once, 64 per address**, waiting ones included | One address takes at most 64. It takes four addresses or more to hold all 256. | New connections wait for a place. One that waits 10 s is closed. | A handshake ends or reaches 10 s |
| **5 s for a PROXY header** | A listed balancer only | Nothing | The connection closes |
| **30 s to show a live token** | Any connection | Nothing | The connection closes |
| **8 requests and 32 KiB read with no live token** | Any connection | Nothing | A live token among what was read, at once: the rest is then read. With none, the connection closes within about 2 s. |
| **32 calls in flight per token** | Whoever holds the token | Other tokens are not affected. That token's next call is refused. | A call ends, within 30 s |
| **32 writes in flight per repository**: `CheckObjects` and `PutObjects`, and `CreateRepository`, counted by the name asked for. | Tokens that may write | Writes to other repositories go on. The next write to that one is refused. | A call ends, within 30 s |
| **16 writes committing at once**, half of `database.max_connections`, 2 s to get a place | Calls that write, from any tokens | Reads go on. A write that waits 2 s is answered `UNAVAILABLE` with `cause` `writes_waiting`, as when a synchronous standby has stopped answering. | A commit is answered |
| **32 database connections** (`database.max_connections`), 2 s to get one | Calls from any tokens. One token can have as many calls in flight as there are connections. | Calls wait their turn, first come first served. One that waits 2 s is answered `UNAVAILABLE`. | A call ends |
| **64 bucket requests** | Calls from any tokens | Calls wait their turn | A request ends, within 25 s |
| **2 large objects assembled at once**, up to about 150 MiB of memory each | Calls that send the last part of an object over 1 MiB | The next one is refused, `limit` `assemblies` | An assembly ends, once its object is committed and walked |
| **2 completeness walks at once**, each reading at most 10,000 objects below those asked about, and 16 MiB | Calls that ask about objects stored before what they reference | Such a call waits 1 s, then answers `PRESENT` without a walk. What a walk does not reach is answered `PRESENT` too. | A walk ends |
| **30 s per call**, 1,100 streams per connection | | | |

**Memory.** Size a replica at 2 GiB. The large objects and walks above took about 620 MiB at most, with trees of 16 MiB, which leaves room for the 1 GiB that a collector's mark may take once collection is served. What the calls in flight decode of smaller objects comes on top.

A call refused at a limit is `RESOURCE_EXHAUSTED` with metadata `limit` and `retry_after_ms`.

### Quotas

A repository may hold only so much that no ref reaches. `PutObjects` is refused, `limit` naming the quota, while the repository is at or over one:

| `[quota]` key | Default | Counts |
| --- | --- | --- |
| `unanchored_objects` | 4,000,000 | objects no ref reaches |
| `unanchored_bytes` | 16 GiB | the bytes of their encodings |
| `unanchored_edge_bytes` | 256 MiB | the ids they reference, 32 bytes each |
| `partial_bytes` | 1 GiB | received parts of objects over 1 MiB |

The count is read before a call stores anything, so the calls in flight together can pass a quota by what they carry. `unanchored_bytes` also counts the bytes of uploads that failed after they were sent to the bucket. A call that only asks what is held and sends last parts is not held to `partial_bytes`, so an upload that lacks its last part can be finished at the quota. One that lacks more, and every whole object, is refused until uploads finish. Expired uploads are not collected yet, so the way out is to raise `[quota] partial_bytes`; a repository has no column of its own for it. A refusal is logged, now and then, with the repository's id. `UpdateRefs` and the collector are not served yet, so nothing is anchored or collected, and a repository's counts only grow. A repository's own limits are the `quota_unanchored_objects`, `quota_unanchored_bytes` and `quota_unanchored_edge_bytes` columns of its `repositories` row; no command sets them yet.

**Before a token.** A connection is read only so far until it shows a live token, because the memory it can make the server hold grows with its requests more than with its bytes. A client with a good token notices nothing, however much it sends as it connects, unless its first 8 calls are all to methods this server does not know: that connection is closed. A client with a dead one is answered for its first 8 calls on a connection, and later ones fail as the connection closes. A new connection fares the same while the tokens are too old to judge one. Measured on macOS, 4,096 connections with no token, sending what cost the most, held under 1 GiB of the server's memory. That leaves out the kernel's socket buffers: what a connection sends past its allowance waits there until it is closed, about 2 MiB each on macOS, and the store does not set how much. A connection that has shown a live token has no such allowance. Whoever holds a token can make each of theirs cost about 22 MiB, so hand tokens out with that in mind.

An IPv6 client counts by its first 64 bits, the prefix one host usually holds all of. Counted one address at a time, one host would have no limit. Whoever holds a shorter prefix, such as a /48, has many of these and many limits. An IPv4 address written as IPv6 (`::ffff:203.0.113.7`) counts as the IPv4 address.

### Backoff

An address is in backoff for 60 s after 10 calls refused for their token within a minute, unless a live token works behind it: a call with one in the last 10 minutes, or an open connection that showed one.

In backoff:

- the address gets **one new connection a second**, and its others are closed before TLS;
- a connection that is refused a token is closed about a second later;
- a call with a live token ends the backoff at once.

A backoff protects no secret. It saves handshakes and log lines. So it slows an address and does not shut it out: a client that keeps retrying with an expired token once every three seconds takes one connection in three, and a neighbor behind the same address gets in within a few tries.

**What a backoff and the per-address limits do not stop.** A machine that shares an address with others can keep them out on purpose. It needs no high rate: in backoff the address gets one new connection a second, so about one connection a second, timed to take that one, can hold out a neighbor with no connection open, one with a valid token included. Out of backoff it takes more, enough to hold the address's 64 handshakes or its 256 connections. While it goes on, new connections from the address mostly fail. Open ones work, and other addresses are not affected. To end it:

1. Find the address in the log: `refusing at a bound` and `an address is in backoff` carry it. An IPv6 one is shown as its /64.
2. Stop that machine, or block it at the firewall or the balancer.
3. If many machines share one address, give the balancer PROXY protocol, or give the machines their own addresses.

## Health, readiness and metrics

The ops port serves `GET /healthz`, `GET /readyz` and `GET /metrics`, and no repository data. It asks for no token, so it listens on `127.0.0.1:9464` unless you set it:

```toml
[ops]
address = "0.0.0.0:9464"
tls = true      # required off loopback; it presents the API's certificate
```

Each replica on one machine needs its own `ops.address`: a second one on the same address does not start.

With `tls = true`, scrape with `scheme: https` and the store's certificate as the CA. In Kubernetes, give the probes `scheme: HTTPS`. The port holds 64 connections, 8 per address, each for 10 s at most.

`/healthz` answers 200 while the process runs. `/readyz` answers 200, or 503 with the checks that fail:

| Check | Fails when |
| --- | --- |
| `serving` | the server was told to stop |
| `migrations` | the database lacks a migration this build lists |
| `database` | no query succeeded in the last 2 s |
| `bucket` | the ownership record was not found in the last 10 s |
| `signing_key` | the current signing key cannot be opened with the KEKs here |
| `feed` | the connection that listens for notices is down |
| `tokens` | the tokens are too old to judge one, so every call is refused |

The body also has `owner_valid` and `blocked_repositories`. Neither makes a replica unready: one that may not write still serves reads.

`reef-store health` asks the server on the same machine, prints the body, and exits 0 when ready and 1 when not, or when nothing answers.

### Metrics

No label names a repository, a token or an address.

| Metric | |
| --- | --- |
| `reef_store_build_info` | `version`, `store_revision`, `api_revision` |
| `reef_store_rpc_requests_total` | calls answered, by `method` and `code` |
| `reef_store_rpc_duration_seconds` | how long they took, by `method` |
| `reef_store_rpc_in_flight` | calls in flight, by `method` |
| `reef_store_connections` | open connections |
| `reef_store_resource_refusals_total` | connections and calls refused, by `limit` |
| `reef_store_auth_refusals_total` | calls refused for their token, by `state` |
| `reef_store_backoff_addresses` | addresses in backoff |
| `reef_store_tls_handshake_failures_total` | handshakes that failed or took too long |
| `reef_store_proxy_refusals_total` | connections from a balancer without a usable header |
| `reef_store_owner_valid` | 1 while this replica may write |
| `reef_store_blocked_repositories` | repositories blocked by a ledger conflict |
| `reef_store_db_pool_connections` | by `state`: `in_use`, `idle`, and requests `waiting`, writes that wait for their half included |
| `reef_store_bucket_requests_total` | attempts at the bucket, by `op` and `outcome` |
| `reef_store_bucket_seconds` | how long an attempt took, by `op` |
| `reef_store_feed_connections_total` | connections made to listen for notices |
| `reef_store_objects_stored_total` | objects stored |
| `reef_store_object_bytes_stored_total` | the bytes of their encodings |
| `reef_store_bucket_corrupt_total` | reads of an object whose bytes in the bucket are gone or are not its own |
| `reef_store_db_transaction_seconds` | how long a write transaction took |
| `reef_store_db_errors_total` | requests that failed on the database |

## What to alert on

| Alert | It means |
| --- | --- |
| `/readyz` fails, or the scrape does | the replica cannot serve; the body names the check |
| `sum(reef_store_owner_valid) == 0` | no replica may write: check the database, the bucket and the log |
| `reef_store_blocked_repositories > 0` | the bucket holds another history of a repository, as after a restore nobody announced |
| `reef_store_bucket_corrupt_total` rises | the bucket lost or altered stored bytes; the log names the repository and the object |
| a rate of `reef_store_rpc_requests_total{code="Unavailable"}` or `{code="DeadlineExceeded"}` | the database or the bucket is failing or slow |
| `reef_store_resource_refusals_total{limit="connections"}` rises | the replica is full: add a replica, or find who holds the connections |
| `reef_store_resource_refusals_total` rises for another `limit` | one token, repository or address is at its limit |
| `reef_store_backoff_addresses > 0` for long, or `reef_store_auth_refusals_total` rises | a client has a bad or expired token, or somebody is trying tokens, or keeping out the others at that address, which [takes no high rate](#backoff) |
| `reef_store_proxy_refusals_total` rises | a balancer is not sending version 2, or a listed address is not a balancer; the log names the address |
| `reef_store_db_pool_connections{state="waiting"} > 0` for long | the database is slow, or the pool is too small |
| `rate(reef_store_feed_connections_total)` stays above zero | the notice connection keeps dropping |

## Stopping it

Send `SIGTERM` or `SIGINT`. Then:

1. `/readyz` answers 503 at once.
2. For `shutdown.drain` (5 s) the server goes on accepting, so a balancer can stop sending. Set it above the balancer's check interval times the number of failed checks it waits for.
3. It stops accepting. Calls in flight have `shutdown.grace` (20 s), and are then ended.
4. It exits 0.

Give your supervisor more than the two together before it kills the process.

The server also stops by itself and exits 1 if it can no longer keep its ownership or hear of a revoked token, so run it under something that starts it again. It exits 2 when the configuration, the keys or the bucket have to be changed first.
