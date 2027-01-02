# The store server

`reef-store` serves the store protocol ([store-protocol.md](store-protocol.md)) over one TLS port, with Postgres for its metadata and an S3-compatible bucket. The decisions behind it are [ADR 0129](adr/0129-store-server.md).

It is built in parts. Today it answers `GetStoreInfo`, `CreateRepository`, `GetRepository`, `CheckObjects`, `PutObjects`, `FetchObjects` and `FetchCommits`. `ConfirmObjects` and the other three services of the protocol answer `UNIMPLEMENTED`, so a store takes objects and gives them back, and moves no ref yet.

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

Postgres needs a session for each of these. A replica holds up to `database.max_connections` of them in its pool and 4 beside it (the ownership lock, the notices, the tokens and the readiness check), and one more while it migrates; each `reef-store` command holds one. With the default of 32 that is 37 a replica, so a Postgres left at its default of 100 sessions serves two.

## What a restore cannot take back

A database put back to an earlier moment has forgotten what was done after it. So the store also keeps two things in the bucket, under `meta/kept/`: a note of every revoked token, and a note of every signing key and when it was retired. `serve` refuses a token that has a note, whatever its database says, and says so in its log. Nothing deletes a note, and a bucket lifecycle rule must not either.

`token revoke`, `key rotate` and `key rewrap` write the database first and the note after. **They exit 0 only once the note is written**, so they need the bucket and its credential, not just the database. When one exits 1 saying there is no note:

| What it says | What is so | What to do |
| --- | --- | --- |
| `the bucket could not be used` | The change is in the database: a revoked token is already refused. A restore to before now would undo it. | Run `token revoke` or `key rewrap` again once the bucket answers. A replica also writes the missing notes when it starts. After `key rotate`, do not run it again, which would rotate once more: restart a replica. |
| `this database does not own the bucket` | The database the command reached has the change, and no note was written. If it is a copy of the store's database, a restored one or an old primary, the store does not have the change. If it is the store's own and only an address differs, the store has it. | For a copy, run the command on the store's own database. Where an address differs, set what the message names (`ownership.instance` or `bucket.instance`), then run `token revoke` or `key rewrap` again. After `key rotate`, restart a replica instead. |

`token list` reads the database, so it shows a token that is refused only for its note as `live`. The log names it: `refusing tokens that were revoked and that the database holds as live`.

**Notes that are missing.** A replica writes the notes its database calls for and the bucket lacks, while it serves. An older store has none, so the first start with this build writes one for every revoked token that has not expired. Until they are written, **restoring the database to before one of those revocations brings its token back**. That is the one gap, and the log says when it is closed. A replica that owns the bucket says so once after each start, also when nothing was missing:

| Log line | |
| --- | --- |
| `revocations in the database have no note in the bucket yet` | the gap is open, with how many in `token_count` |
| `revocations still have no note` | a try failed, with how many are left; the replica tries again, also after it has lost the bucket and got it back |
| `every revocation made before` a time `has its note` | closed, for the revocations the database held at that time |

A revocation made while the notes are written is written by its own `token revoke`. Where `token revoke` exits 1, run it again. A replica also writes the note at its next start.

After `key rewrap`, keep the old KEK listed until the command has succeeded.

**If a KEK leaked**, the order matters:

1. List the new KEK first in `signing.kek_files` on every replica, keep the old one after it, and restart them.
2. Run `key rewrap`.
3. Run `key rotate`.

`rotate` seals the new signing key under the KEK of the one it retires, so run before `rewrap` it puts the new key under the leaked KEK. Old backups and old object versions stay readable with the leaked KEK until they expire, the store's TLS private key among them.

**Stop every replica before you restore the database**, and start them again afterwards. A replica left running goes on refusing the tokens it knows were revoked, but it can also go on writing, where the restored database still holds the ownership record's last commit.

A replica lists the notes again after it has lost its connection to Postgres. Where the bucket does not answer then, it refuses every call as `tokens_unread` until the bucket does.

Whoever holds the bucket's credential can write a note and so revoke a token. Delete the note and restart the replicas. No note makes a token work again.

## One bucket, one name

The ownership record names where it lies, as `{address}/{name}/{prefix}`, so that a copy of the store's files cannot be served as the store: a replica whose configuration names another place writes nothing, and `serve` exits 2. `name` and `prefix` are `bucket.name` and `bucket.prefix`. The address is `bucket.instance`, by default the endpoint's `host:port`: the host in lowercase, an IPv6 address in brackets in its shortest form, and 443 or 80 where the endpoint names no port.

Where replicas, or the hosts you run commands on, reach one bucket by different addresses, give them all one address:

```toml
[bucket]
instance = "s3.internal:443"   # any name with no `/`
```

A record that already holds an address takes no other, so set `instance` to the one the error message shows. `instance` stands for the address alone: another bucket name or prefix is refused all the same.

**To move a store to a bucket with another name or prefix:**

1. Stop every replica, and run no `reef-store` command until step 5.
2. Copy every object under the prefix to the new place.
3. In the copy, take the `"home"` field out of `{prefix}meta/owner`, and change nothing else. The record then names no place, and the next owner's first beat writes the new one.
4. Delete `{prefix}meta/owner` from the old place. A replica left pointed there then writes nothing and is not ready, and `init` refuses it. Without this it would take the old files for the store's.
5. Point every replica and command host at the new place, and start them.

To record a new address for the same bucket there is nothing to copy or delete: with every replica stopped, take `home` out of the record itself (step 3), then start them.

Never take `home` out while a replica runs: two places would be written as one.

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
| **2 calls assembling large objects at once**, up to about 150 MiB of memory each | Calls that send the last part of an object over 1 MiB | The next one is refused, `limit` `assemblies` | A call has committed and walked what it assembled |
| **2 completeness walks at once**, each reading at most 10,000 objects below those asked about, and 16 MiB | Calls that ask about objects stored before what they reference | Such a call waits 1 s, then answers `PRESENT` without a walk. What a walk does not reach is answered `PRESENT` too. | A walk ends |
| **30 s per call**. For a fetch it covers only the call's handler: its first frame can come later; 1,100 streams per connection | | | |
| **16 fetch streams per token**, 64 per repository | Whoever holds the token; tokens that may read the repository | Other tokens and repositories are not affected until 64 streams are on one repository. The next stream is refused, `limit` `fetch_streams_per_token` or `fetch_streams_per_repository` | A stream ends, or its client cancels it |
| **320 MiB held by fetch streams**, half of it by one token. A stream counts as 4 MiB, and to that are added its plan, a large object it is sending, and, while the plan is made, the trees it holds decoded. A plan with no room for the trees it has just read is not refused for them: it keeps its part of the decoding memory, below, for one turn of its walk, and what is left counts then. The last 32 MiB is for a token holding at most 5 MiB | Tokens that may read. **Two tokens are enough to fill it**, and a reader that takes one frame a minute keeps its part | Large fetches by others are refused or ended, `limit` `fetch_memory`, for as long as the holders go on. A small fetch still gets through, unless about eight tokens fetch something small at that moment. A fetch that would pass half of it alone is refused for good: a `FetchCommits` that would send more than about 4.2 million commits of a line, and a clone of fewer where branches left long before they were merged (one measured passed at 1.8 million and was refused at 2.25 million), so a clone of a history that long ([#816](https://github.com/reef-vcs/reef/issues/816)), and a `CLOSURE_FILES` fetch of more than about 2.09 million objects under one root (`CLOSURE_TREES` and then the files by id, or `path_prefixes`, get through) | A stream ends |
| **Half the pool's connections for the streams' reads**, half of those for one token | Tokens that may read | One token leaves others half of them, and its own wait their turn; two or more tokens can take them all. A commit plan reads its rows some hundred at a time. A query whose rows are not all read in 7 s is given up, and its call answers `UNAVAILABLE` | A read ends |
| **2 wide fetch plans at once**, 1 for a token: a plan that reads 1 MiB of segments in one round, or holds 24 MiB. A round reads at most 8 MiB | Tokens that may read. Two tokens can hold both places | Another wide plan waits, 30 s at most, then is refused, `limit` `fetch_wide`; narrow ones go on, with 32 MiB of the 128 MiB for decoding trees that wide ones do not take | A plan is made |
| **128 MiB for the trees that fetch plans decode**, 96 MiB of it for one token. A round holds its part from before its trees are read until they are decoded, or, where its stream has no room for the decoded trees, until one turn of their walk is done | Tokens that may read. Two tokens can fill it | Other tokens have 32 MiB of it at least beside one token. A round that finds no room waits, behind those that asked before it | A round's trees are decoded, or a turn ends |
| **Fetch plans walking their trees at once**: half the host's cores, at least one, and half of those for a token at most, at least one. **On a host with fewer than 4 cores there is one place, and one token can hold it** | Tokens that may read | A plan waits for a place for each round, and again after at most 1,048,576 of a round's work (the units of the next row), or one tree and its haves where those take more, so one long walk does not keep it. Places go to those waiting in the order they came, so they go round between tokens. Where there is one place, two tokens that fetch beside directories of hundreds of thousands of entries can make others wait a second or more | A turn ends: a round is walked, or has done that much work |
| **The walk of one fetch**, 67,108,864: a tree entry counts 1, a round of reads 16,384, 16 places looked ahead at 1, 256 bytes of trees read 1, or 16 bytes read a second time, and 256 entries of the haves' trees read in looking ahead 1. Beside one tree, a walk uses the haves' trees in the order the request lists them, up to 32 MiB of them together, and may send what only a later one holds. A `FetchCommits` counts 1 for each commit and each parent it looks at, and 16,384 a query | A fetch of a tree some 4,000 levels deep, of thousands of roots over directories of thousands of entries, or one made to read the same trees over. One call still walks about 2 GiB of trees. A `FetchCommits` of an old branch beside a have some 16 million commits above it | The fetch is refused for good, `limit` `fetch_walk` | It does not recur with fewer ids or haves in the call |
| **1,024 parents and 2,047 trees a commit** | Tokens that may write | A `PutObjects` that carries such a commit is refused whole, `limit` `commit_parents` or `commit_trees`, naming it | Never: it is a limit of the store, not of the repository's format |
| **60 s for a reader to take a frame** | The reader of a fetch stream | Its stream ends `UNAVAILABLE`, `cause` `reader_stalled`; 5 s later its connection is closed if it has not taken that | |

**Memory.** Size a replica at 2 GiB. It is not measured on Linux, which is where replicas run. Measured on macOS, release build, each figure on the head of the pull request named, and none of them again since:

| What | Memory | From |
| --- | --- | --- |
| Large objects completing, walks of trees of 16 MiB and 64 fetch streams listing 390,000 missing files, all at once | about 570 MiB in use; up to 1.66 GB in all with what the allocator kept | [#810](https://github.com/reef-vcs/reef/pull/810) |
| 64 fetch streams (4 tokens), peak of a freshly started server: of 40 objects of 200 KiB | about 210 MiB (one stream: 11 MiB) | #810 |
| of one object of 16 MiB | about 410 MiB (one stream: 65 MiB) | #810 |
| walking a tree of 16 MiB | about 500 MiB | #810 |
| listing a tree's 390,000 missing files | about 1.1 GiB (one stream: 124 MiB) | #810 |
| A full `FetchObjects` of a million objects | about 140 MiB more | #810 |
| What one `FetchCommits` holds of a history of 1,198,691 commits with 160,000 merges: a clone, and one new merge | 108 MiB, and 2 MiB | [#821](https://github.com/reef-vcs/reef/pull/821) |

What the calls in flight decode of smaller objects comes on top. Fetch plans decode trees in 128 MiB, as above. Collection is not served yet, and what its mark may take beside this is to be measured first.

**Known: what one fetch can read from the bucket.** A round reads at most 8 MiB of segments, whatever lies between its trees included, and the walk's limit allows about 4,096 rounds. So one fetch can make a replica read about 32 GiB to get a few small trees, without being refused for it. A token has one plan that reads so much at a time, since a round of 1 MiB makes its plan wide.

A call refused at a limit is `RESOURCE_EXHAUSTED` with metadata `limit` and `retry_after_ms`, except where the same call would be refused however long it waited: then it is `INVALID_ARGUMENT` with `limit`, and clients do not retry it. A fetch stream that has begun can be refused too, and its client resumes from the last `resume_token`.

**Readers.** A client has to read each fetch stream it opens, or cancel it. Streams on one connection share its flow control, so a client that reads one of them to its end before it starts on the next can leave the others without a frame taken for 60 s. The server cannot reset a stream whose reader takes nothing, so it closes the connection, which ends that client's other calls on it too. It does so 5 s after it ends a stream for a stall or for a token that stopped working, and 60 s after any other ending that is not taken. **Give each party a connection of its own:** behind an HTTP/2 proxy that carries several tokens over one, one of them can end the others' calls.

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
| `reef_store_stream_frames_total` | frames fetch streams sent |
| `reef_store_stream_bytes_total` | the bytes of the objects in them |
| `reef_store_stream_stalls_total` | fetch streams ended because their reader took no frame |
| `reef_store_stream_connections_closed_total` | connections closed because a stream's ending was not taken |
| `reef_store_db_transaction_seconds` | how long a write transaction took |
| `reef_store_db_errors_total` | requests that failed on the database |

## What to alert on

| Alert | It means |
| --- | --- |
| `/readyz` fails, or the scrape does | the replica cannot serve; the body names the check |
| `sum(reef_store_owner_valid) == 0` | no replica may write: check the database, the bucket and the log |
| a log line `refusing tokens that were revoked`, or `was retired` | the database is older than the bucket: it was restored or rewound |
| `reef_store_blocked_repositories > 0` | the bucket holds another history of a repository, as after a restore nobody announced |
| `reef_store_bucket_corrupt_total` rises | the bucket lost or altered stored bytes; the log names the repository and one such object, at most every 10 s |
| `reef_store_stream_stalls_total` or `reef_store_stream_connections_closed_total` rises | a client opens fetch streams and does not read them, or shares a connection with one that does not |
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
