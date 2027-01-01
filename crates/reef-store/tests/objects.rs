//! `CheckObjects` and `PutObjects` against a served store: segments and their
//! rows, completeness, partial uploads, the usage counters and quotas, and the
//! rows that tell the collector what a writer revived (ADR 0129 decisions 5,
//! 6, 7 and 10).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]
#![allow(
    clippy::cast_possible_wrap,
    reason = "the lengths of a test's own objects, beside the bigint columns that hold them"
)]

mod support;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use rand::seq::SliceRandom as _;
use rand::{RngExt as _, SeedableRng as _};
use rand_chacha::ChaCha8Rng;
use reef_api::store::auth::Scope;
use reef_api::store::v1;
use reef_api::store::v1::object_service_client::ObjectServiceClient;
use reef_objects::{ChunkList, Commit, Entry, EntryValue, Object, ObjectId, Person, Tree};
use reef_store::bucket::fault::{FailPoint, FaultBucket, KeyMatch};
use reef_store::testing::{ManualClock, Timings};
use reef_store::{Seams, Server, ServerHandle};
use reef_store_testing::MemoryStore;
use support::TestServices;
use support::client;
use support::store::{TestStore, until};
use tokio::time::{Instant, sleep, timeout};
use tonic::codec::CompressionEncoding;
use tonic::transport::Channel;

const PART: usize = 1 << 20;
const MISSING: i32 = v1::ObjectState::Missing as i32;
const PRESENT: i32 = v1::ObjectState::Present as i32;
const COMPLETE: i32 = v1::ObjectState::Complete as i32;
const UNSPECIFIED: i32 = v1::ObjectState::Unspecified as i32;

/// An object's id and canonical encoding.
type Encoded = (ObjectId, Vec<u8>);

fn encode(object: &Object<'_>) -> Encoded {
    let mut bytes = Vec::new();
    object.encode(&mut bytes);
    (ObjectId::of(&bytes), bytes)
}

fn blob(content: &[u8]) -> Encoded {
    encode(&Object::Blob(content))
}

/// A tree of files, each a blob of `size` bytes under its own name.
fn tree(files: &[(ObjectId, u64)]) -> Encoded {
    let names: Vec<String> = (0..files.len()).map(|at| format!("f{at:06}")).collect();
    let entries = names
        .iter()
        .zip(files)
        .map(|(name, (id, size))| Entry {
            name,
            value: EntryValue::File {
                id: *id,
                executable: false,
                size: *size,
            },
            git_mode: None,
        })
        .collect();
    encode(&Object::Tree(Tree { entries }))
}

fn commit(parent: ObjectId, tree: ObjectId, description: &str) -> Encoded {
    let person = Person {
        name: "A Test",
        email: "test@example.test",
        millis: 1_700_000_000_000,
        tz_minutes: 0,
    };
    encode(&Object::Commit(Commit {
        parents: vec![parent],
        predecessors: Vec::new(),
        trees: vec![tree],
        labels: Vec::new(),
        change_id: [7; 16],
        description,
        author: person.clone(),
        committer: person,
        git_origin: &[],
        signature: &[],
    }))
}

/// A commit over `PART`, which only goes up in parts.
fn large_commit(fill: char) -> Encoded {
    let description = String::from(fill).repeat(PART + PART / 2);
    commit(ObjectId::ROOT_COMMIT, ObjectId::EMPTY_TREE, &description)
}

fn part(object: &Encoded, offset: usize) -> v1::ObjectPart {
    let (id, bytes) = object;
    v1::ObjectPart {
        id: id.as_bytes().to_vec(),
        size: bytes.len() as u64,
        offset: offset as u64,
        data: bytes[offset..bytes.len().min(offset + PART)].to_vec(),
        complete: false,
    }
}

/// One served store with one repository, and a `write` token of it.
struct Served {
    store: TestStore,
    server: ServerHandle,
    channel: Channel,
    admin: String,
    token: String,
    faults: Arc<FaultBucket>,
    clock: Arc<ManualClock>,
    repo: String,
}

impl Served {
    async fn start(services: &TestServices) -> Self {
        Self::with(TestStore::start(services).await).await
    }

    async fn with(store: TestStore) -> Self {
        Self::timed(store, Timings::default()).await
    }

    async fn timed(store: TestStore, timings: Timings) -> Self {
        let faults = store.faults();
        let clock = Arc::new(ManualClock::default());
        let admin = client::token(&store.config, Scope::Admin).await;
        let token = client::token(&store.config, Scope::Write).await;
        let mut seams = Seams::default();
        seams.bucket = Some(faults.clone());
        seams.clock = clock.clone();
        let timings = Timings {
            token_poll: Duration::from_millis(100),
            ..timings
        };
        let server = Server::start(&store.config, seams.with_timings(timings))
            .await
            .unwrap();
        server.store().hooks().poll().await;
        let channel = client::connect(server.api_addr(), &server.pin())
            .await
            .unwrap();
        let repo = client::create(&channel, &admin, "objects")
            .await
            .unwrap()
            .repository
            .unwrap()
            .id;
        Self {
            store,
            server,
            channel,
            admin,
            token,
            faults,
            clock,
            repo,
        }
    }

    /// Moves the server's clocks on, and waits until it has read the lease
    /// and the tokens again, which are as old.
    async fn advance(&self, by: Duration) {
        self.clock.advance(by);
        self.server.store().hooks().poll().await;
        until("the tokens are read again", async || {
            client::check(&self.channel, &self.token, &self.repo, &[])
                .await
                .is_ok()
        })
        .await;
    }

    /// Moves the clocks past the store's retention window, and so past every
    /// `retained_until` set before.
    async fn expire(&self) -> Duration {
        let window = self
            .count("SELECT retention_window_secs FROM store_meta")
            .await;
        let window = Duration::from_secs(window.unsigned_abs());
        assert!(window >= Duration::from_hours(24), "{window:?}");
        self.advance(window + Duration::from_hours(1)).await;
        window
    }

    async fn check(&self, ids: &[ObjectId]) -> Vec<i32> {
        client::check(&self.channel, &self.token, &self.repo, ids)
            .await
            .unwrap()
            .states
    }

    async fn put(&self, objects: &[&Encoded]) -> v1::PutObjectsResponse {
        self.try_put(&self.token, objects).await.unwrap()
    }

    async fn try_put(
        &self,
        token: &str,
        objects: &[&Encoded],
    ) -> Result<v1::PutObjectsResponse, tonic::Status> {
        let objects = objects.iter().map(|(_, bytes)| bytes.clone()).collect();
        client::put(&self.channel, token, &self.repo, objects, Vec::new()).await
    }

    async fn put_part(&self, token: &str, part: v1::ObjectPart) -> v1::PartResult {
        client::put(&self.channel, token, &self.repo, Vec::new(), vec![part])
            .await
            .unwrap()
            .parts
            .remove(0)
    }

    async fn sql(&self) -> tokio_postgres::Client {
        self.store.sql().await
    }

    async fn count(&self, query: &str) -> i64 {
        self.sql().await.query_one(query, &[]).await.unwrap().get(0)
    }

    /// Each segment row's state, byte length and count of live objects.
    async fn segments(&self) -> Vec<(i16, i64, i32)> {
        self.sql()
            .await
            .query(
                "SELECT state, bytes, live FROM segments ORDER BY created_at, segment_id",
                &[],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect()
    }

    /// The repository's usage, summed over its stripes: unanchored bytes,
    /// objects and edge bytes, and partial bytes.
    async fn usage(&self) -> [i64; 4] {
        let row = self
            .sql()
            .await
            .query_one(
                "SELECT sum(unanchored_bytes)::bigint, sum(unanchored_objects)::bigint,
                        sum(unanchored_edge_bytes)::bigint, sum(partial_bytes)::bigint
                 FROM repo_usage",
                &[],
            )
            .await
            .unwrap();
        [row.get(0), row.get(1), row.get(2), row.get(3)]
    }

    /// What the usage counters have to be.
    async fn recount(&self) -> [i64; 4] {
        let sql = self.sql().await;
        let objects = sql
            .query_one(
                "SELECT COALESCE(sum(size), 0)::bigint, count(*),
                        COALESCE(sum(length(edges)), 0)::bigint
                 FROM objects WHERE NOT anchored",
                &[],
            )
            .await
            .unwrap();
        let partial = sql
            .query_one(
                "SELECT COALESCE(sum(length(data)), 0)::bigint FROM partial_parts",
                &[],
            )
            .await
            .unwrap();
        [
            objects.get(0),
            objects.get(1),
            objects.get(2),
            partial.get(0),
        ]
    }

    /// Whether no transaction holds the repository's fence.
    async fn fence_is_free(&self) -> bool {
        let repo = i64::from_str_radix(&self.repo, 16)
            .unwrap_or_else(|_| u64::from_str_radix(&self.repo, 16).unwrap().cast_signed());
        self.sql()
            .await
            .batch_execute(&format!(
                "BEGIN; SET LOCAL lock_timeout = '300ms';
                 SELECT pg_advisory_xact_lock({repo}); COMMIT"
            ))
            .await
            .is_ok()
    }

    /// The bytes of each segment in the bucket, as its row names them.
    async fn assert_segments_are_as_long_as_their_rows(&self) {
        let rows = self
            .sql()
            .await
            .query(
                "SELECT encode(segment_id, 'hex'), bytes FROM segments WHERE state = 1",
                &[],
            )
            .await
            .unwrap();
        for row in rows {
            let (segment, bytes): (String, i64) = (row.get(0), row.get(1));
            let name = format!("r/{}/s/{segment}", self.repo);
            let held = self.store.object(&name).await.expect("the segment");
            assert_eq!(held.len() as i64, bytes, "{name}");
        }
    }
}

fn detail(status: &tonic::Status) -> reef_api::v1::ErrorDetail {
    reef_api::error::detail(status).expect("a detail")
}

#[tokio::test(flavor = "multi_thread")]
async fn one_call_writes_one_segment() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a");
    let b = blob(b"bb");
    let dir = tree(&[(a.0, 1), (b.0, 2)]);
    // Named twice, stored once.
    let put = served.put(&[&a, &b, &dir, &a]).await;
    assert_eq!(
        put.ids,
        [&a, &b, &dir, &a].map(|(id, _)| id.as_bytes().to_vec())
    );
    assert_eq!(put.states, [COMPLETE; 4]);
    let bytes = (a.1.len() + b.1.len() + dir.1.len()) as i64;
    assert_eq!(served.segments().await, [(1, bytes, 3)]);
    served.assert_segments_are_as_long_as_their_rows().await;
    assert_eq!(served.check(&[dir.0, b.0]).await, [COMPLETE; 2]);
    assert_eq!(served.usage().await, served.recount().await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_call_writes_nothing_for_held_objects() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a");
    let b = blob(b"bb");
    served.put(&[&a]).await;
    served.put(&[&a]).await;
    assert_eq!(served.segments().await, [(1, a.1.len() as i64, 1)]);
    // Only what is new goes into the next segment.
    served.put(&[&a, &b]).await;
    let mut segments = served.segments().await;
    segments.sort_unstable();
    assert_eq!(
        segments,
        [(1, a.1.len() as i64, 1), (1, b.1.len() as i64, 1)]
    );
}

/// The pending row is committed before the PUT, and the object is missing
/// until its own row is: a segment that landed with its answer lost is left
/// pending, for the sweep.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_is_missing_until_its_row_commits() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"an object whose answer is lost");

    served
        .faults
        .fail(KeyMatch::Segments, FailPoint::Stall(Duration::from_secs(2)));
    let put = tokio::spawn({
        let (channel, token, repo) = (
            served.channel.clone(),
            served.token.clone(),
            served.repo.clone(),
        );
        let bytes = a.1.clone();
        async move { client::put(&channel, &token, &repo, vec![bytes], Vec::new()).await }
    });
    // While the PUT is under way the row is committed and no fence is held.
    until("the pending row", async || {
        served.segments().await == [(0, a.1.len() as i64, 0)]
    })
    .await;
    assert!(served.fence_is_free().await);
    assert_eq!(served.check(&[a.0]).await, [MISSING]);
    assert_eq!(put.await.unwrap().unwrap().states, [COMPLETE]);

    let b = blob(b"another");
    // Every attempt lands and loses its answer.
    for _ in 0..3 {
        served.faults.fail(KeyMatch::Segments, FailPoint::PutAfter);
    }
    let refused = served.try_put(&served.token, &[&b]).await.unwrap_err();
    assert_eq!(refused.code(), tonic::Code::Unavailable, "{refused:?}");
    assert_eq!(served.check(&[b.0]).await, [MISSING]);
    let mut segments = served.segments().await;
    segments.sort_unstable();
    assert_eq!(
        segments,
        [(0, b.1.len() as i64, 0), (1, a.1.len() as i64, 1)]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn completeness_is_set_on_insert_children_first() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a");
    let dir = tree(&[(a.0, 1)]);
    let tip = commit(ObjectId::ROOT_COMMIT, dir.0, "tip");
    // Parents before children in one call.
    let put = served.put(&[&tip, &dir, &a]).await;
    assert_eq!(put.states, [COMPLETE; 3]);
    assert_eq!(
        served
            .count("SELECT count(*) FROM objects WHERE complete")
            .await,
        3
    );
    // A file entry that lies about its size is never complete.
    let lying = tree(&[(a.0, 2)]);
    assert_eq!(served.put(&[&lying]).await.states, [PRESENT]);
    assert_eq!(served.check(&[lying.0]).await, [PRESENT]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parent_first_upload_becomes_complete_on_check() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a");
    let dir = tree(&[(a.0, 1)]);
    let tip = commit(ObjectId::ROOT_COMMIT, dir.0, "tip");
    assert_eq!(served.put(&[&tip]).await.states, [PRESENT]);
    assert_eq!(served.put(&[&dir]).await.states, [PRESENT]);
    assert_eq!(served.check(&[tip.0, dir.0]).await, [PRESENT; 2]);
    served.put(&[&a]).await;
    let complete = "SELECT count(*) FROM objects WHERE complete";
    assert_eq!(served.count(complete).await, 1, "nothing is asked yet");
    assert_eq!(served.check(&[tip.0]).await, [COMPLETE]);
    assert_eq!(
        served.count(complete).await,
        3,
        "the walk marks what it saw"
    );
}

/// An object put again after its closure arrived answers `COMPLETE`, as
/// `MemoryStore` does.
#[tokio::test(flavor = "multi_thread")]
async fn a_put_of_a_held_parent_walks_it() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a");
    let dir = tree(&[(a.0, 1)]);
    served.put(&[&dir]).await;
    served.put(&[&a]).await;
    assert_eq!(served.put(&[&dir]).await.states, [COMPLETE]);
}

/// A walk holds what it reads, so it reads only so many bytes: past that an
/// object answers `PRESENT`, and asking about what is under it gets further.
#[tokio::test(flavor = "multi_thread")]
async fn a_walk_reads_only_so_many_bytes() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let child = blob(b"a");
    // Trees of nearly 1 MiB, each under one root, with the blob to come.
    let trees: Vec<Encoded> = (0..20)
        .map(|at| {
            let names: Vec<String> = (0..7400).map(|n| format!("{at:02}-{n:0>96}")).collect();
            let entries = names
                .iter()
                .map(|name| Entry {
                    name,
                    value: EntryValue::File {
                        id: child.0,
                        executable: false,
                        size: 1,
                    },
                    git_mode: None,
                })
                .collect();
            encode(&Object::Tree(Tree { entries }))
        })
        .collect();
    let sizes: Vec<usize> = trees.iter().map(|(_, bytes)| bytes.len()).collect();
    assert!(
        sizes
            .iter()
            .all(|size| *size > PART * 9 / 10 && *size <= PART),
        "{sizes:?}"
    );
    let names: Vec<String> = (0..trees.len()).map(|at| format!("d{at:02}")).collect();
    let entries = names
        .iter()
        .zip(&trees)
        .map(|(name, (id, _))| Entry {
            name,
            value: EntryValue::Tree(*id),
            git_mode: None,
        })
        .collect();
    let root = encode(&Object::Tree(Tree { entries }));
    for three in trees.chunks(3) {
        served.put(&three.iter().collect::<Vec<_>>()).await;
    }
    served.put(&[&root]).await;
    served.put(&[&child]).await;

    assert_eq!(served.check(&[root.0]).await, [PRESENT]);
    for eight in trees.chunks(8) {
        let ids: Vec<ObjectId> = eight.iter().map(|(id, _)| *id).collect();
        assert_eq!(served.check(&ids).await, vec![COMPLETE; ids.len()]);
    }
    assert_eq!(served.check(&[root.0]).await, [COMPLETE]);
}

/// One root whose closure is whole is marked complete beside one that is not.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_answers_each_root_for_itself() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a");
    let absent = blob(b"absent");
    let whole = tree(&[(a.0, 1)]);
    let holed = tree(&[(absent.0, 6)]);
    served.put(&[&whole, &holed]).await;
    served.put(&[&a]).await;
    assert_eq!(served.check(&[holed.0, whole.0]).await, [PRESENT, COMPLETE]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_corrupt_segment_completes_nothing() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a");
    let dir = tree(&[(a.0, 1)]);
    served.put(&[&dir]).await;
    let segment: String = served
        .sql()
        .await
        .query_one("SELECT encode(segment_id, 'hex') FROM segments", &[])
        .await
        .unwrap()
        .get(0);
    let mut altered = dir.1.clone();
    *altered.last_mut().unwrap() ^= 1;
    served
        .store
        .client()
        .put(
            &served.store.key(&format!("r/{}/s/{segment}", served.repo)),
            altered.into(),
            reef_store::bucket::Condition::None,
        )
        .await
        .unwrap();
    served.put(&[&a]).await;
    assert_eq!(served.check(&[dir.0]).await, [PRESENT]);
    // Cut short, the range asked for is not there to be answered.
    for length in [dir.1.len() - 1, 0] {
        served
            .store
            .client()
            .put(
                &served.store.key(&format!("r/{}/s/{segment}", served.repo)),
                dir.1[..length].to_vec().into(),
                reef_store::bucket::Condition::None,
            )
            .await
            .unwrap();
        assert_eq!(served.check(&[dir.0]).await, [PRESENT], "{length} bytes");
    }
    let metrics = metrics(&served).await;
    assert!(
        metrics.contains("reef_store_bucket_corrupt_total 3\n"),
        "{metrics}"
    );
}

/// The ops port's metrics text.
async fn metrics(served: &Served) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut stream = tokio::net::TcpStream::connect(served.server.ops_addr())
        .await
        .unwrap();
    stream
        .write_all(b"GET /metrics HTTP/1.1\r\nhost: ops\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).await.unwrap();
    text
}

/// What a restore check or a later follower reads with: the database and the
/// bucket, and no server.
#[tokio::test(flavor = "multi_thread")]
async fn objects_are_read_with_no_server() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let objects: Vec<Encoded> = (0..3u32).map(|at| blob(&at.to_le_bytes())).collect();
    let large = large_commit('a');
    served.put(&objects.iter().collect::<Vec<_>>()).await;
    served.put_part(&served.token, part(&large, 0)).await;
    served.put_part(&served.token, part(&large, PART)).await;
    served.server.shutdown().await;

    let absent = blob(b"never stored");
    let ids = [objects[2].0, absent.0, large.0, objects[0].0];
    let read = reef_store::testing::read_objects(
        &served.store.config,
        served.store.s3.clone(),
        &served.repo,
        &ids,
    )
    .await;
    let wanted = [
        Some(objects[2].1.clone()),
        None,
        Some(large.1),
        Some(objects[0].1.clone()),
    ];
    assert_eq!(read, ids.into_iter().zip(wanted).collect::<Vec<_>>());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_large_object_is_assembled_from_its_parts() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let large = large_commit('a');
    let probe = v1::ObjectPart {
        data: Vec::new(),
        ..part(&large, 0)
    };
    assert_eq!(
        served.put_part(&served.token, probe.clone()).await.received,
        0
    );
    let first = served.put_part(&served.token, part(&large, 0)).await;
    assert_eq!((first.received, first.state), (PART as u64, 0));
    assert_eq!(served.usage().await, [0, 0, 0, PART as i64]);
    assert_eq!(served.usage().await, served.recount().await);
    let again = served.put_part(&served.token, part(&large, 0)).await;
    assert_eq!(again.received, PART as u64, "a repeated part is ignored");
    let last = served.put_part(&served.token, part(&large, PART)).await;
    assert_eq!(
        (last.received, last.state),
        (large.1.len() as u64, COMPLETE)
    );
    assert_eq!(served.check(&[large.0]).await, [COMPLETE]);
    assert_eq!(served.segments().await, [(1, large.1.len() as i64, 1)]);
    served.assert_segments_are_as_long_as_their_rows().await;
    assert_eq!(served.usage().await, served.recount().await);
    assert_eq!(
        served.count("SELECT count(*) FROM partial_uploads").await,
        0
    );
    // A part of what is held says so, whoever sends it.
    let held = served.put_part(&served.token, part(&large, 0)).await;
    assert_eq!(
        (held.received, held.state),
        (large.1.len() as u64, COMPLETE)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_assembly_keeps_nothing() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let large = large_commit('a');
    served.put_part(&served.token, part(&large, 0)).await;
    let mut wrong = part(&large, PART);
    wrong.data[0] ^= 1;
    let refused = client::put(
        &served.channel,
        &served.token,
        &served.repo,
        Vec::new(),
        vec![wrong],
    )
    .await
    .unwrap_err();
    assert_eq!(detail(&refused).reason, reef_api::error::OBJECT_INVALID);
    assert_eq!(
        served.count("SELECT count(*) FROM partial_uploads").await,
        0
    );
    assert_eq!(served.usage().await, [0; 4]);
    assert_eq!(served.check(&[large.0]).await, [MISSING]);
    assert_eq!(
        served
            .count("SELECT count(*) FROM segments WHERE state = 1")
            .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn parts_are_per_caller() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let other = client::token(&served.store.config, Scope::Write).await;
    until("the second token", async || {
        client::check(&served.channel, &other, &served.repo, &[])
            .await
            .is_ok()
    })
    .await;
    let large = large_commit('a');
    served.put_part(&served.token, part(&large, 0)).await;
    let probe = v1::ObjectPart {
        data: Vec::new(),
        ..part(&large, 0)
    };
    assert_eq!(served.put_part(&other, probe.clone()).await.received, 0);
    let mut garbage = part(&large, 0);
    garbage.data.fill(0xee);
    assert_eq!(served.put_part(&other, garbage).await.received, PART as u64);
    let done = served.put_part(&served.token, part(&large, PART)).await;
    assert_eq!(done.state, COMPLETE);
    // The other caller's bytes are still its own, and counted.
    assert_eq!(served.usage().await, served.recount().await);
    assert_eq!(served.usage().await[3], PART as i64);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_completions_of_one_upload_store_it_once() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let large = large_commit('a');
    served.put_part(&served.token, part(&large, 0)).await;
    // Both assemble and PUT before either takes the partial row again.
    for _ in 0..2 {
        served
            .faults
            .fail(KeyMatch::Segments, FailPoint::Stall(Duration::from_secs(1)));
    }
    let (one, two) = tokio::join!(
        served.put_part(&served.token, part(&large, PART)),
        served.put_part(&served.token, part(&large, PART)),
    );
    assert_eq!((one.state, two.state), (COMPLETE, COMPLETE));
    let states: Vec<i16> = served.segments().await.iter().map(|row| row.0).collect();
    assert_eq!(
        {
            let mut states = states;
            states.sort_unstable();
            states
        },
        [1, 2],
        "the losing segment is dead"
    );
    assert_eq!(served.usage().await, served.recount().await);
}

/// The bucket is waited for with no fence held, and no row lock a small write
/// needs, for a completing part as for a segment of whole objects.
#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_large_object_put_blocks_no_writer() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let large = large_commit('a');
    served.put_part(&served.token, part(&large, 0)).await;
    served.faults.fail(
        KeyMatch::LargerThan(PART as u64),
        FailPoint::Stall(Duration::from_secs(3)),
    );
    let completing = tokio::spawn({
        let (channel, token, repo) = (
            served.channel.clone(),
            served.token.clone(),
            served.repo.clone(),
        );
        let last = part(&large, PART);
        async move { client::put(&channel, &token, &repo, Vec::new(), vec![last]).await }
    });
    until("the pending row", async || {
        served
            .count("SELECT count(*) FROM segments WHERE state = 0")
            .await
            == 1
    })
    .await;
    assert!(served.fence_is_free().await);
    let small = blob(b"small");
    let started = Instant::now();
    let put = timeout(Duration::from_millis(500), served.put(&[&small]))
        .await
        .expect("a small write waits for no large one");
    assert_eq!(put.states, [COMPLETE]);
    timeout(Duration::from_millis(500), served.check(&[small.0]))
        .await
        .expect("a check waits for no large write");
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(!completing.is_finished());
    completing.await.unwrap().unwrap();
}

/// No two calls wait for each other. A disk that stops for seconds makes one
/// run into its lock timeout all the same, so a call is sent again as a client
/// sends it, and the deadlocks Postgres counted are what must be none.
#[tokio::test(flavor = "multi_thread")]
async fn overlapping_uploads_do_not_deadlock() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::new(&services).await;
    // Room for 16 calls at once.
    store.config.database.max_connections = 40;
    store.init().await;
    let served = Served::with(store).await;
    let pool: Vec<Encoded> = (0..1200u32).map(|at| blob(&at.to_le_bytes())).collect();
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    let mut sent_again = 0;
    for round in 0..200 {
        // A fresh window each round, overlapping the last.
        let window = &pool[round * 5..round * 5 + 40];
        let calls = (0..16).map(|_| {
            let mut ids: Vec<Vec<u8>> = window.iter().map(|(_, bytes)| bytes.clone()).collect();
            ids.shuffle(&mut rng);
            ids.truncate(30);
            put_until_answered(&served, ids)
        });
        for answer in futures::future::join_all(calls).await {
            sent_again += answer.unwrap_or_else(|status| {
                panic!(
                    "round {round}: {status:?}\n{}",
                    served.store.postgres_errors()
                )
            });
        }
    }
    assert_eq!(served.usage().await, served.recount().await);
    // A call that was sent again may have left its segment behind.
    let pending = served
        .count("SELECT count(*) FROM segments WHERE state = 0")
        .await;
    assert!(pending <= sent_again, "{pending} of {sent_again}");
    // A backend reports what it counted when it ends.
    served.server.shutdown().await;
    let sql = served.store.sql().await;
    until("the server's connections end", async || {
        let others = "SELECT count(*) FROM pg_stat_activity
                      WHERE datname = current_database() AND pid <> pg_backend_pid()";
        sql.query_one(others, &[]).await.unwrap().get::<_, i64>(0) == 0
    })
    .await;
    let deadlocks = "SELECT deadlocks FROM pg_stat_database WHERE datname = current_database()";
    let deadlocks: i64 = sql.query_one(deadlocks, &[]).await.unwrap().get(0);
    assert_eq!(deadlocks, 0, "{}", served.store.postgres_errors());
}

/// A `PutObjects` of `objects`, sent again on `UNAVAILABLE` after the wait the
/// answer names, five times at most. Answers how often it was sent again.
async fn put_until_answered(served: &Served, objects: Vec<Vec<u8>>) -> Result<i64, tonic::Status> {
    let mut again = 0;
    loop {
        let sent = client::put(
            &served.channel,
            &served.token,
            &served.repo,
            objects.clone(),
            Vec::new(),
        );
        let Err(status) = sent.await else {
            return Ok(again);
        };
        if status.code() != tonic::Code::Unavailable || again == 5 {
            return Err(status);
        }
        again += 1;
        let wait = detail(&status).metadata["retry_after_ms"].parse().unwrap();
        sleep(Duration::from_millis(wait)).await;
    }
}

/// The kind of a walk from scratch over what is stored.
fn walk_is_clean(held: &HashMap<ObjectId, Vec<u8>>, root: ObjectId) -> bool {
    let mut walk = reef_store_core::closure::ClosureWalk::new(&[root], None);
    while let Some(ids) = walk.wants() {
        for id in ids {
            let node = held.get(&id).map(|bytes| {
                let (facts, edges) = reef_store_core::objects::inspect(bytes).unwrap();
                reef_store_core::closure::Node {
                    facts,
                    complete: false,
                    edges: Some(edges),
                }
            });
            walk.feed(id, node);
        }
    }
    walk.finish().clean()
}

/// A random graph of blobs, trees and commits, some of which name what is
/// never uploaded or lie about a size.
fn graph(rng: &mut ChaCha8Rng) -> Vec<Encoded> {
    let mut blobs: Vec<(ObjectId, u64)> = Vec::new();
    let mut trees: Vec<ObjectId> = Vec::new();
    let mut commits: Vec<ObjectId> = vec![ObjectId::ROOT_COMMIT];
    let mut objects = Vec::new();
    for at in 0..40u32 {
        let object = match rng.random_range(0..4) {
            0 | 1 => {
                let content = format!("blob {at}").into_bytes();
                let object = blob(&content);
                // One in ten is never uploaded.
                blobs.push((object.0, content.len() as u64));
                if rng.random_range(0..10) == 0 {
                    continue;
                }
                object
            }
            2 => {
                let mut files = Vec::new();
                for _ in 0..rng.random_range(0..4) {
                    if let Some(&(id, size)) = blobs.get(rng.random_range(0..blobs.len().max(1))) {
                        let lie = u64::from(rng.random_range(0..20) == 0);
                        files.push((id, size + lie));
                    }
                }
                let object = tree(&files);
                trees.push(object.0);
                object
            }
            _ => {
                let parent = commits[rng.random_range(0..commits.len())];
                let root = trees
                    .get(rng.random_range(0..trees.len().max(1)))
                    .copied()
                    .unwrap_or(ObjectId::EMPTY_TREE);
                let object = commit(parent, root, &format!("commit {at}"));
                commits.push(object.0);
                object
            }
        };
        objects.push(object);
    }
    objects
}

/// The `complete` flag is never set on what a walk from scratch would refuse,
/// and what a call checks or puts answers as that walk does.
#[tokio::test(flavor = "multi_thread")]
async fn stored_complete_flags_equal_a_full_walk() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    for seed in 0..20 {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let repo = client::create(&served.channel, &served.admin, &format!("seed/{seed}"))
            .await
            .unwrap()
            .repository
            .unwrap()
            .id;
        let mut objects = graph(&mut rng);
        objects.shuffle(&mut rng);
        let mut held: HashMap<ObjectId, Vec<u8>> = HashMap::new();
        let mut rest = objects.as_slice();
        while !rest.is_empty() {
            let take = rng.random_range(1..=rest.len().min(8));
            let (batch, later) = rest.split_at(take);
            rest = later;
            let put = client::put(
                &served.channel,
                &served.token,
                &repo,
                batch.iter().map(|(_, bytes)| bytes.clone()).collect(),
                Vec::new(),
            )
            .await
            .unwrap();
            held.extend(batch.iter().cloned());
            for ((id, _), state) in batch.iter().zip(&put.states) {
                let wanted = if walk_is_clean(&held, *id) {
                    COMPLETE
                } else {
                    PRESENT
                };
                assert_eq!(*state, wanted, "seed {seed}: put {id:?}");
            }
            let asked: Vec<ObjectId> = held
                .keys()
                .copied()
                .filter(|_| rng.random_range(0..3) == 0)
                .collect();
            let states = client::check(&served.channel, &served.token, &repo, &asked)
                .await
                .unwrap()
                .states;
            for (id, state) in asked.iter().zip(states) {
                let wanted = if walk_is_clean(&held, *id) {
                    COMPLETE
                } else {
                    PRESENT
                };
                assert_eq!(state, wanted, "seed {seed}: check {id:?}");
            }
            let flagged = served
                .sql()
                .await
                .query(
                    "SELECT object_id FROM objects
                     WHERE complete AND repo_id = ('x' || $1)::bit(64)::bigint",
                    &[&repo],
                )
                .await
                .unwrap();
            for row in flagged {
                let id = ObjectId::from_bytes(row.get::<_, &[u8]>(0)).unwrap();
                assert!(walk_is_clean(&held, id), "seed {seed}: {id:?} is not whole");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn usage_counters_are_exact() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let other = client::token(&served.store.config, Scope::Write).await;
    until("the second token", async || {
        client::check(&served.channel, &other, &served.repo, &[])
            .await
            .is_ok()
    })
    .await;
    let mut rng = ChaCha8Rng::seed_from_u64(3);
    let objects = graph(&mut rng);
    let large = [large_commit('a'), large_commit('b')];
    for round in 0..40 {
        let token = if round % 2 == 0 {
            &served.token
        } else {
            &other
        };
        let batch: Vec<&Encoded> = objects
            .iter()
            .filter(|_| rng.random_range(0..5) == 0)
            .collect();
        served.try_put(token, &batch).await.unwrap();
        let object = &large[rng.random_range(0..2)];
        let offset = PART * rng.random_range(0..2);
        served.put_part(token, part(object, offset)).await;
    }
    let counted = served.recount().await;
    assert_eq!(served.usage().await, counted);
    assert!(counted[0] > 0 && counted[2] > 0, "{counted:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_quota_refuses_with_retry_after() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a");
    let dir = tree(&[(a.0, 1)]);
    served.put(&[&a, &dir]).await;
    let large = large_commit('a');
    served.put_part(&served.token, part(&large, 0)).await;
    let [bytes, objects, edges, partial] = served.usage().await;
    let sql = served.sql().await;
    // Each of the repository's own limits, at what it holds, then one above.
    for (column, at, limit) in [
        ("quota_unanchored_bytes", bytes, "unanchored_bytes"),
        ("quota_unanchored_objects", objects, "unanchored_objects"),
        (
            "quota_unanchored_edge_bytes",
            edges,
            "unanchored_edge_bytes",
        ),
    ] {
        sql.execute(&format!("UPDATE repositories SET {column} = $1"), &[&at])
            .await
            .unwrap();
        let refused = served.try_put(&served.token, &[&a]).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::ResourceExhausted, "{limit}");
        let detail = detail(&refused);
        assert_eq!(detail.reason, "");
        assert_eq!(detail.metadata["limit"], limit);
        assert_eq!(detail.metadata["retry_after_ms"], "1000");
        sql.execute(
            &format!("UPDATE repositories SET {column} = $1"),
            &[&(at + 1)],
        )
        .await
        .unwrap();
        served.put(&[&a]).await;
    }
    // Partial bytes have the configured limit alone.
    assert_eq!(partial, PART as i64);
    served.server.shutdown().await;
    let mut lowered = served.store.config.clone();
    lowered.quota.partial_bytes = partial.unsigned_abs();
    let again = Server::start(&lowered, Seams::default()).await.unwrap();
    again.store().hooks().poll().await;
    let channel = client::connect(again.api_addr(), &again.pin())
        .await
        .unwrap();
    let refused = client::put(&channel, &served.token, &served.repo, vec![a.1], Vec::new())
        .await
        .unwrap_err();
    assert_eq!(detail(&refused).metadata["limit"], "partial_bytes");
}

/// The quota is read before the call writes, so the calls in flight together
/// can pass it, by no more than they carry.
#[tokio::test(flavor = "multi_thread")]
async fn the_quota_overshoots_by_at_most_the_calls_in_flight() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::new(&services).await;
    store.config.quota.unanchored_objects = 10;
    store.init().await;
    let served = Served::with(store).await;
    let objects: Vec<Encoded> = (0..200u32).map(|at| blob(&at.to_le_bytes())).collect();
    let chunks: Vec<Vec<&Encoded>> = objects
        .chunks(5)
        .take(8)
        .map(|chunk| chunk.iter().collect())
        .collect();
    let calls = chunks
        .iter()
        .map(|chunk| served.try_put(&served.token, chunk));
    let answers = futures::future::join_all(calls).await;
    let stored = served.count("SELECT count(*) FROM objects").await;
    let accepted = answers.iter().filter(|answer| answer.is_ok()).count() as i64;
    assert_eq!(stored, 5 * accepted);
    assert!(stored <= 10 + 8 * 5, "{stored}");
    assert!(stored >= 10, "{stored}");
    let refused = served
        .try_put(&served.token, &[&objects[199]])
        .await
        .unwrap_err();
    assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
}

async fn resurrected(served: &Served) -> HashSet<Vec<u8>> {
    served
        .sql()
        .await
        .query("SELECT object_id FROM gc_resurrected", &[])
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn extending_an_expired_object_records_a_resurrection() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a");
    let b = blob(b"b");
    let dir = tree(&[(a.0, 1)]);
    served.put(&[&a, &b, &dir]).await;
    assert_eq!(resurrected(&served).await, HashSet::new(), "new objects");
    served.check(&[a.0, b.0]).await;
    assert_eq!(resurrected(&served).await, HashSet::new(), "still retained");

    let window = served.expire().await;
    served.check(&[b.0]).await;
    assert_eq!(
        resurrected(&served).await,
        HashSet::from([b.0.as_bytes().to_vec()])
    );
    // A new parent of an expired child: the child is what is named.
    let parent = tree(&[(a.0, 1), (b.0, 1)]);
    served.put(&[&parent]).await;
    assert_eq!(
        resurrected(&served).await,
        HashSet::from([a.0.as_bytes().to_vec(), b.0.as_bytes().to_vec()])
    );
    // And a put of an expired object names it.
    served.put(&[&dir]).await;
    assert!(
        resurrected(&served)
            .await
            .contains(dir.0.as_bytes().as_slice())
    );
    // What the calls after the move kept is kept a window from the later time.
    let kept: i64 = served
        .sql()
        .await
        .query_one(
            "SELECT count(*) FROM objects
             WHERE retained_until > now() + make_interval(secs => $1)",
            &[&(window.as_secs_f64() * 1.5)],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(kept, 3, "b, the parent and dir");
}

/// An object a ref reaches is never collected, so a check writes nothing for
/// it.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_extends_only_what_is_not_anchored() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a");
    let b = blob(b"b");
    served.put(&[&a, &b]).await;
    let sql = served.sql().await;
    sql.execute(
        "UPDATE objects SET anchored = true WHERE object_id = $1",
        &[&a.0.as_bytes().as_slice()],
    )
    .await
    .unwrap();
    served.expire().await;
    let rows = async || {
        sql.query(
            "SELECT object_id, xmin::text, retained_until::text FROM objects ORDER BY object_id",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| {
            (
                row.get::<_, Vec<u8>>(0),
                row.get::<_, String>(1),
                row.get::<_, String>(2),
            )
        })
        .collect::<Vec<_>>()
    };
    let before = rows().await;
    assert_eq!(served.check(&[a.0, b.0]).await, [COMPLETE; 2]);
    let after = rows().await;
    for (was, is) in before.iter().zip(&after) {
        let anchored = was.0 == a.0.as_bytes();
        assert_eq!(was == is, anchored, "{was:?} {is:?}");
    }
    assert_eq!(
        resurrected(&served).await,
        HashSet::from([b.0.as_bytes().to_vec()])
    );
}

/// Object existence is per repository: another repository's object is missing,
/// and is stored again.
#[tokio::test(flavor = "multi_thread")]
async fn check_objects_never_reveals_another_repository() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a secret of one repository");
    let dir = tree(&[(a.0, a.1.len() as u64)]);
    served.put(&[&a, &dir]).await;
    let other = client::create(&served.channel, &served.admin, "other")
        .await
        .unwrap()
        .repository
        .unwrap()
        .id;
    let states = client::check(&served.channel, &served.token, &other, &[a.0, dir.0])
        .await
        .unwrap()
        .states;
    assert_eq!(states, [MISSING; 2]);
    // A parent there does not become complete over this one's child.
    let put = client::put(
        &served.channel,
        &served.token,
        &other,
        vec![dir.1.clone()],
        Vec::new(),
    )
    .await
    .unwrap();
    assert_eq!(put.states, [PRESENT]);
    assert_eq!(
        served.count("SELECT count(*) FROM objects").await,
        3,
        "each repository has its own row"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_blocked_repository_takes_no_object() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a");
    served.put(&[&a]).await;
    served
        .sql()
        .await
        .batch_execute(
            "UPDATE repositories SET blocked_at = now(), blocked_kind = 1,
                 blocked_epoch = 1, blocked_sequence = 1",
        )
        .await
        .unwrap();
    let refused = client::check(&served.channel, &served.token, &served.repo, &[a.0])
        .await
        .unwrap_err();
    assert_eq!(support::store::cause(&refused), "repository_blocked");
    let refused = served.try_put(&served.token, &[&a]).await.unwrap_err();
    assert_eq!(support::store::cause(&refused), "repository_blocked");
}

/// `zstd` is offered, and the 4 MiB limit of a message holds for what it
/// decompresses to.
#[tokio::test(flavor = "multi_thread")]
async fn a_compressed_call_is_bounded_by_what_it_holds() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let mut compressing = ObjectServiceClient::new(served.channel.clone())
        .send_compressed(CompressionEncoding::Zstd)
        .accept_compressed(CompressionEncoding::Zstd);
    let zeros = blob(&vec![0; 200_000]);
    let message = |objects| v1::PutObjectsRequest {
        repository: served.repo.clone(),
        objects,
        parts: Vec::new(),
    };
    let put = compressing
        .put_objects(client::request(
            message(vec![zeros.1.clone()]),
            &served.token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(put.states, [COMPLETE]);
    // 6 MiB of zeros, which travels as a few hundred bytes.
    let refused = compressing
        .put_objects(client::request(
            message(vec![vec![0; 1 << 20]; 6]),
            &served.token,
        ))
        .await
        .unwrap_err();
    assert!(
        refused.message().contains("size limit"),
        "refused before it is all read: {refused:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replica_without_the_lease_writes_no_object() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a");
    served.put(&[&a]).await;
    served.server.shutdown().await;
    let mut seams = Seams::default();
    seams.clock = served.clock.clone();
    let mut by_hand = Timings::default();
    by_hand.replica.background = false;
    let again = Server::start(&served.store.config, seams.with_timings(by_hand))
        .await
        .unwrap();
    again.store().hooks().poll().await;
    served.clock.advance(Duration::from_secs(31));
    sleep(Duration::from_millis(100)).await;
    let channel = client::connect(again.api_addr(), &again.pin())
        .await
        .unwrap();
    let refused = client::check(&channel, &served.token, &served.repo, &[a.0])
        .await
        .unwrap_err();
    assert_eq!(support::store::cause(&refused), "not_owner");
    let refused = client::put(&channel, &served.token, &served.repo, vec![a.1], Vec::new())
        .await
        .unwrap_err();
    assert_eq!(support::store::cause(&refused), "not_owner");
}

/// Puts `object` in parts, and answers the last part's result.
async fn put_in_parts(served: &Served, object: &Encoded) -> v1::PartResult {
    let mut last = None;
    for offset in (0..object.1.len()).step_by(PART) {
        last = Some(served.put_part(&served.token, part(object, offset)).await);
    }
    last.expect("a part")
}

/// A tree that names `id` as a subtree under each of `names`.
fn dir_of(names: &[String], id: ObjectId) -> Encoded {
    let entries = names
        .iter()
        .map(|name| Entry {
            name,
            value: EntryValue::Tree(id),
            git_mode: None,
        })
        .collect();
    encode(&Object::Tree(Tree { entries }))
}

/// Has every commit refuse a complete row that names one which is not, as
/// decision 6's anchoring would find it: it marks children first, and only
/// complete rows.
async fn refuse_an_open_flag(served: &Served) {
    served
        .sql()
        .await
        .batch_execute(
            "CREATE FUNCTION complete_is_closed() RETURNS trigger LANGUAGE plpgsql AS
                 $$ BEGIN
                     IF NEW.complete AND EXISTS (
                         SELECT 1
                         FROM generate_series(0, COALESCE(length(NEW.edges), 0) / 32 - 1) AS at
                         LEFT JOIN objects child
                             ON child.repo_id = NEW.repo_id
                             AND child.object_id = substring(NEW.edges FROM at * 32 + 1 FOR 32)
                         WHERE child.complete IS NOT TRUE)
                     THEN
                         RAISE EXCEPTION 'a complete row names one that is not';
                     END IF;
                     RETURN NULL;
                 END $$;
             CREATE CONSTRAINT TRIGGER complete_is_closed
                 AFTER INSERT OR UPDATE OF complete ON objects
                 DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
                 EXECUTE FUNCTION complete_is_closed();",
        )
        .await
        .unwrap();
}

fn spawn_put(
    served: &Served,
    objects: &[&Encoded],
    parts: Vec<v1::ObjectPart>,
) -> tokio::task::JoinHandle<Result<v1::PutObjectsResponse, tonic::Status>> {
    let (channel, token, repo) = (
        served.channel.clone(),
        served.token.clone(),
        served.repo.clone(),
    );
    let objects: Vec<Vec<u8>> = objects.iter().map(|(_, bytes)| bytes.clone()).collect();
    tokio::spawn(async move { client::put(&channel, &token, &repo, objects, parts).await })
}

/// One write token asking about wide trees holds no runtime thread: the walk
/// copies no edge list, and runs where blocking work does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_wide_trees_do_not_hold_the_server() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let other = client::token(&served.store.config, Scope::Write).await;
    until("the second token", async || {
        client::check(&served.channel, &other, &served.repo, &[])
            .await
            .is_ok()
    })
    .await;
    let names: Vec<String> = (0..200_000).map(|at| format!("{at:05x}")).collect();
    let absent = blob(b"never stored");
    let child = {
        let entries = names
            .iter()
            .map(|name| Entry {
                name,
                value: EntryValue::File {
                    id: absent.0,
                    executable: false,
                    size: 12,
                },
                git_mode: None,
            })
            .collect();
        encode(&Object::Tree(Tree { entries }))
    };
    let parent = dir_of(&names, child.0);
    // A walk reads in the order it came to ask, so the child is loaded when the
    // parent's entries name it, which is when copying its edges for each entry
    // cost their product.
    let root = {
        let entries = [("a", child.0), ("b", parent.0)]
            .map(|(name, id)| Entry {
                name,
                value: EntryValue::Tree(id),
                git_mode: None,
            })
            .to_vec();
        encode(&Object::Tree(Tree { entries }))
    };
    // One walk reads all three.
    assert!(child.1.len() + parent.1.len() + root.1.len() <= 16 * PART);
    let small = blob(b"small");
    served.put(&[&small]).await;
    let bound = Duration::from_secs(25);
    for object in [&child, &parent] {
        let put = timeout(bound, put_in_parts(&served, object))
            .await
            .expect("an upload");
        assert_eq!(put.state, PRESENT);
    }
    let put = timeout(bound, served.put(&[&root]))
        .await
        .expect("a put and its walk");
    assert_eq!(put.states, [PRESENT]);

    let walks: Vec<_> = (0..6)
        .map(|_| {
            let (channel, token, repo) = (
                served.channel.clone(),
                served.token.clone(),
                served.repo.clone(),
            );
            let ids = [root.0];
            tokio::spawn(async move { client::check(&channel, &token, &repo, &ids).await })
        })
        .collect();
    sleep(Duration::from_millis(300)).await;
    for _ in 0..3 {
        let answer = timeout(
            Duration::from_secs(5),
            client::check(&served.channel, &other, &served.repo, &[small.0]),
        )
        .await
        .expect("another token's call is answered");
        assert_eq!(answer.unwrap().states, [COMPLETE]);
    }
    for walk in walks {
        let answer = timeout(bound, walk).await.expect("a walk ends");
        assert_eq!(answer.unwrap().unwrap().states, [PRESENT]);
    }
}

/// Two walks wait on the bucket and hold every place; calls that need no walk
/// are answered all the same.
#[tokio::test(flavor = "multi_thread")]
async fn calls_that_walk_nothing_are_answered_while_walks_run() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let other = client::token(&served.store.config, Scope::Write).await;
    until("the second token", async || {
        client::check(&served.channel, &other, &served.repo, &[])
            .await
            .is_ok()
    })
    .await;
    let small = blob(b"small");
    served.put(&[&small]).await;
    let holed: Vec<Encoded> = (0..2_u8).map(|at| tree(&[(blob(&[at]).0, 1)])).collect();
    served.put(&holed.iter().collect::<Vec<_>>()).await;
    for _ in &holed {
        served
            .faults
            .fail(KeyMatch::Segments, FailPoint::Stall(Duration::from_secs(8)));
    }
    let walks: Vec<_> = holed
        .iter()
        .map(|(id, _)| {
            let (channel, token, repo) = (
                served.channel.clone(),
                served.token.clone(),
                served.repo.clone(),
            );
            let id = *id;
            tokio::spawn(async move { client::check(&channel, &token, &repo, &[id]).await })
        })
        .collect();
    sleep(Duration::from_millis(500)).await;
    let answered = timeout(Duration::from_secs(3), async {
        let added = blob(b"added meanwhile");
        let put = client::put(
            &served.channel,
            &other,
            &served.repo,
            vec![added.1],
            Vec::new(),
        )
        .await
        .unwrap();
        let checked = client::check(&served.channel, &other, &served.repo, &[small.0])
            .await
            .unwrap();
        (put.states, checked.states)
    })
    .await
    .expect("they wait for no walk");
    assert_eq!(answered, (vec![COMPLETE], vec![COMPLETE]));
    // A call that has to walk finds no place, and soon answers what is true
    // of any stored object.
    let late = blob(b"late");
    let waiting = tree(&[(late.0, 4)]);
    served.put(&[&waiting]).await;
    served.put(&[&late]).await;
    let states = timeout(Duration::from_secs(3), served.check(&[waiting.0]))
        .await
        .expect("no call waits long for a place");
    assert_eq!(states, [PRESENT]);
    assert!(walks.iter().all(|walk| !walk.is_finished()));
    for walk in walks {
        assert_eq!(walk.await.unwrap().unwrap().states, [PRESENT]);
    }
    assert_eq!(served.check(&[waiting.0]).await, [COMPLETE]);
}

/// A writer that was paused between its start and its commit judges what has
/// expired by the time of its commit, not of its start: whole objects and a
/// completing part alike.
#[tokio::test(flavor = "multi_thread")]
async fn a_writer_that_was_paused_records_what_it_revives() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let leaf = blob(b"leaf");
    let child = tree(&[(leaf.0, 4)]);
    let base = commit(ObjectId::ROOT_COMMIT, ObjectId::EMPTY_TREE, "base");
    served.put(&[&leaf, &child, &base]).await;
    let large = commit(base.0, ObjectId::EMPTY_TREE, &"x".repeat(PART + 10));
    served.put_part(&served.token, part(&large, 0)).await;
    let window = served
        .count("SELECT retention_window_secs FROM store_meta")
        .await;
    // Ten minutes before what is held expires.
    let nearly = Duration::from_secs(window.unsigned_abs()).saturating_sub(Duration::from_mins(10));
    served.advance(nearly).await;
    assert_eq!(resurrected(&served).await, HashSet::new());

    let parent = dir_of(&["d".to_owned()], child.0);
    for _ in 0..2 {
        served
            .faults
            .fail(KeyMatch::Segments, FailPoint::Stall(Duration::from_secs(3)));
    }
    let whole = spawn_put(&served, &[&parent], Vec::new());
    let completing = spawn_put(&served, &[], vec![part(&large, PART)]);
    until("the pending rows", async || {
        served
            .count("SELECT count(*) FROM segments WHERE state = 0")
            .await
            == 2
    })
    .await;
    // The machine sleeps for 20 minutes and goes on, its lease renewed.
    served.advance(Duration::from_mins(20)).await;
    whole.await.unwrap().unwrap();
    completing.await.unwrap().unwrap();
    assert_eq!(
        resurrected(&served).await,
        HashSet::from([child.0, base.0].map(|id| id.as_bytes().to_vec()))
    );
}

/// Another caller stores the middle of a chain first, before its child is
/// there. The call that holds the whole chain leaves no complete parent over
/// that row, even before any walk.
#[tokio::test(flavor = "multi_thread")]
async fn a_parent_is_never_complete_over_an_unflagged_child() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    refuse_an_open_flag(&served).await;
    let child = blob(b"child");
    let middle = tree(&[(child.0, 5)]);
    let parent = dir_of(&["x".to_owned()], middle.0);
    served.faults.fail(
        KeyMatch::LargerThan(middle.1.len() as u64),
        FailPoint::Stall(Duration::from_secs(2)),
    );
    let all = spawn_put(&served, &[&child, &middle, &parent], Vec::new());
    until("the pending row", async || {
        served
            .count("SELECT count(*) FROM segments WHERE state = 0")
            .await
            == 1
    })
    .await;
    assert_eq!(served.put(&[&middle]).await.states, [PRESENT]);
    assert_eq!(all.await.unwrap().unwrap().states, [COMPLETE; 3]);
    let complete = "SELECT count(*) FROM objects WHERE complete";
    assert_eq!(served.count(complete).await, 3);
}

/// Calls at once over one graph, each in its own order, and no commit leaves a
/// complete row naming one that is not.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_uploads_never_flag_a_parent_over_an_unflagged_child() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::new(&services).await;
    store.config.database.max_connections = 40;
    store.init().await;
    let served = Served::with(store).await;
    refuse_an_open_flag(&served).await;
    for seed in 0..30 {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let repo = client::create(&served.channel, &served.admin, &format!("seed/{seed}"))
            .await
            .unwrap()
            .repository
            .unwrap()
            .id;
        let objects = graph(&mut rng);
        // One call holds the whole graph, and its PUT is stalled while five
        // others store it a few objects at a time, in their own orders, so
        // that they reach parents before the children have committed.
        served.faults.fail(
            KeyMatch::LargerThan(1000),
            FailPoint::Stall(Duration::from_millis(100)),
        );
        let uploads = (0..6).map(|at| {
            let mut order: Vec<Vec<u8>> = objects.iter().map(|(_, bytes)| bytes.clone()).collect();
            order.shuffle(&mut rng);
            let size = if at == 0 { order.len() } else { 2 };
            let (served, repo) = (&served, &repo);
            async move {
                for batch in order.chunks(size) {
                    client::put(
                        &served.channel,
                        &served.token,
                        repo,
                        batch.to_vec(),
                        Vec::new(),
                    )
                    .await
                    .unwrap_or_else(|status| panic!("seed {seed}: {status:?}"));
                }
            }
        });
        futures::future::join_all(uploads).await;
    }
}

/// The widest commit the format allows: the column holds its parents.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_of_as_many_parents_as_fit_is_stored() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let of = |parents: u32, description: &str| {
        let person = Person {
            name: "A Test",
            email: "test@example.test",
            millis: 1,
            tz_minutes: 0,
        };
        encode(&Object::Commit(Commit {
            parents: (0..parents)
                .map(|at| ObjectId::of(&at.to_le_bytes()))
                .collect(),
            predecessors: Vec::new(),
            trees: vec![ObjectId::EMPTY_TREE],
            labels: Vec::new(),
            change_id: [7; 16],
            description,
            author: person.clone(),
            committer: person,
            git_origin: &[],
            signature: &[],
        }))
    };
    let parents = 524_000;
    // Up to exactly 16 MiB, the largest object, by the description.
    // The description's length takes one byte more once it is not empty.
    let pad = (16 << 20) - of(parents, "").1.len() - 1;
    let widest = of(parents, &"x".repeat(pad));
    assert_eq!(widest.1.len(), 16 << 20);
    let put = put_in_parts(&served, &widest).await;
    assert_eq!((put.received, put.state), (16 << 20, PRESENT));
    let row = served
        .sql()
        .await
        .query_one("SELECT parent_count, size FROM objects", &[])
        .await
        .unwrap();
    assert_eq!(
        (row.get::<_, i32>(0), row.get::<_, i32>(1)),
        (parents as i32, 16 << 20)
    );
}

/// The most bytes a chunk list can declare: the format's integers have 63
/// bits, which `content_size` holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_list_of_the_largest_declared_size_is_stored() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let [one, two] = [blob(b"one"), blob(b"two")].map(|(id, _)| id);
    let largest = i64::MAX.unsigned_abs();
    let list = encode(&Object::ChunkList(ChunkList {
        level: 4,
        total_size: largest,
        children: vec![(one, largest / 2), (two, largest - largest / 2)],
    }));
    assert_eq!(served.put(&[&list]).await.states, [PRESENT]);
    assert_eq!(
        served.count("SELECT content_size FROM objects").await,
        i64::MAX
    );
    assert_eq!(served.check(&[list.0]).await, [PRESENT]);
}

/// The most entries one call may carry fill one segment.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_of_as_many_objects_as_fit_is_one_segment() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let blobs: Vec<Encoded> = (0..4096_u32).map(|at| blob(&at.to_le_bytes())).collect();
    served.put(&blobs.iter().collect::<Vec<_>>()).await;
    let bytes: usize = blobs.iter().map(|(_, bytes)| bytes.len()).sum();
    assert_eq!(served.segments().await, [(1, bytes as i64, 4096)]);
    assert_eq!(served.usage().await, served.recount().await);
}

/// Bytes whose row never went live are in the bucket, or may be, and count.
#[tokio::test(flavor = "multi_thread")]
async fn a_segment_left_pending_counts_against_the_quota() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::new(&services).await;
    store.config.quota.unanchored_bytes = 1000;
    store.init().await;
    let served = Served::with(store).await;
    let lost = blob(&[1; 2000]);
    for _ in 0..3 {
        served.faults.fail(KeyMatch::Segments, FailPoint::PutAfter);
    }
    served.try_put(&served.token, &[&lost]).await.unwrap_err();
    assert_eq!(served.usage().await, [0; 4]);
    let refused = served
        .try_put(&served.token, &[&blob(b"a")])
        .await
        .unwrap_err();
    assert_eq!(detail(&refused).metadata["limit"], "unanchored_bytes");
}

/// Another caller completes the object first: this caller's upload of it is
/// dropped as soon as it is told so.
#[tokio::test(flavor = "multi_thread")]
async fn a_partial_upload_of_a_held_object_is_dropped() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let other = client::token(&served.store.config, Scope::Write).await;
    until("the second token", async || {
        client::check(&served.channel, &other, &served.repo, &[])
            .await
            .is_ok()
    })
    .await;
    let large = large_commit('a');
    served.put_part(&served.token, part(&large, 0)).await;
    served.put_part(&other, part(&large, 0)).await;
    served.put_part(&other, part(&large, PART)).await;
    let last = served.put_part(&served.token, part(&large, PART)).await;
    assert_eq!(
        (last.received, last.state),
        (large.1.len() as u64, COMPLETE)
    );
    assert_eq!(
        served.count("SELECT count(*) FROM partial_uploads").await,
        0
    );
    assert_eq!(served.usage().await, served.recount().await);
}

/// At the quota of partial bytes, what frees them still goes through, and
/// nothing that adds to them.
#[tokio::test(flavor = "multi_thread")]
async fn at_the_partial_quota_the_last_parts_still_go_through() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::new(&services).await;
    store.config.quota.partial_bytes = 2 << 20;
    store.init().await;
    let served = Served::with(store).await;
    let [a, b, c] = ['a', 'b', 'c'].map(large_commit);
    served.put_part(&served.token, part(&a, 0)).await;
    served.put_part(&served.token, part(&b, 0)).await;
    let refused = async |parts: Vec<v1::ObjectPart>, objects: Vec<Vec<u8>>| {
        let answer =
            client::put(&served.channel, &served.token, &served.repo, objects, parts).await;
        detail(&answer.expect_err("over the quota")).metadata["limit"].clone()
    };
    // A part that adds, alone or beside one that completes, and a whole object.
    assert_eq!(
        refused(vec![part(&c, 0)], Vec::new()).await,
        "partial_bytes"
    );
    assert_eq!(
        refused(vec![part(&a, PART), part(&c, 0)], Vec::new()).await,
        "partial_bytes"
    );
    assert_eq!(
        refused(vec![part(&a, PART)], vec![blob(b"x").1]).await,
        "partial_bytes"
    );
    // The other limits hold for a call that only completes.
    // `reef-sync` asks what is held before it sends a part: how a person's
    // retry of an interrupted upload begins.
    let probe = |object: &Encoded| v1::ObjectPart {
        data: Vec::new(),
        ..part(object, 0)
    };
    for (object, received) in [(&a, PART as u64), (&c, 0)] {
        let held = served.put_part(&served.token, probe(object)).await;
        assert_eq!((held.received, held.state), (received, UNSPECIFIED));
    }
    let sql = served.sql().await;
    sql.batch_execute("UPDATE repositories SET quota_unanchored_objects = 0")
        .await
        .unwrap();
    assert_eq!(
        refused(vec![part(&a, PART)], Vec::new()).await,
        "unanchored_objects"
    );
    sql.batch_execute("UPDATE repositories SET quota_unanchored_objects = NULL")
        .await
        .unwrap();
    for last in [&a, &b] {
        let done = served.put_part(&served.token, part(last, PART)).await;
        assert_eq!(done.state, COMPLETE);
    }
    served.put(&[&blob(b"x")]).await;
}

/// Rows of `count` objects in one repository, without their bytes.
async fn seed_rows(served: &Served, repo: &str, count: u32) {
    let sql = served.sql().await;
    sql.batch_execute(&format!(
        "INSERT INTO segments
             (repo_id, segment_id, state, bytes, live, live_bytes, created_at)
         SELECT ('x{repo}')::bit(64)::bigint, decode(md5('{repo}' || g), 'hex'), 1, 1000, 100,
                1000, now()
         FROM generate_series(0, {count} / 100) AS g;
         INSERT INTO objects
             (repo_id, object_id, kind, size, segment_id, segment_offset, complete,
              retained_until, created_at)
         SELECT ('x{repo}')::bit(64)::bigint, sha256(convert_to('{repo}' || g, 'UTF8')), 1, 10,
                decode(md5('{repo}' || (g % ({count} / 100))), 'hex'), 0, true,
                now() + interval '30 days', now()
         FROM generate_series(1, {count}) AS g"
    ))
    .await
    .unwrap();
}

/// A repository made since the last `ANALYZE` is one the planner expects a row
/// of. Every statement by id still looks its ids up, and the roots of a walk
/// do not use up its budget.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_the_statistics_do_not_know_is_checked_in_time() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    seed_rows(&served, &served.repo, 100_000).await;
    served
        .sql()
        .await
        .batch_execute(
            "ALTER TABLE objects SET (autovacuum_enabled = false);
             ALTER TABLE segments SET (autovacuum_enabled = false);
             ANALYZE objects; ANALYZE segments",
        )
        .await
        .unwrap();
    let repo = client::create(&served.channel, &served.admin, "new")
        .await
        .unwrap()
        .repository
        .unwrap()
        .id;
    seed_rows(&served, &repo, 100_000).await;
    // 10,000 trees, each stored before the one blob they all name.
    let leaf = blob(b"leaf");
    let trees: Vec<Encoded> = (0..10_000_u32)
        .map(|at| {
            let name = format!("f{at}");
            encode(&Object::Tree(Tree {
                entries: vec![Entry {
                    name: &name,
                    value: EntryValue::File {
                        id: leaf.0,
                        executable: false,
                        size: 4,
                    },
                    git_mode: None,
                }],
            }))
        })
        .collect();
    let bound = Duration::from_secs(40);
    let put = async |objects: &[Encoded]| {
        let objects = objects.iter().map(|(_, bytes)| bytes.clone()).collect();
        timeout(
            bound,
            client::put(&served.channel, &served.token, &repo, objects, Vec::new()),
        )
        .await
        .expect("an upload in time")
        .unwrap()
        .states
    };
    for three in trees.chunks(4096) {
        put(three).await;
    }
    put(std::slice::from_ref(&leaf)).await;
    let ids: Vec<ObjectId> = trees.iter().map(|(id, _)| *id).collect();
    let states = timeout(
        bound,
        client::check(&served.channel, &served.token, &repo, &ids),
    )
    .await
    .expect("a check in time")
    .unwrap()
    .states;
    assert_eq!(states, vec![COMPLETE; ids.len()]);
    assert_eq!(put(&trees[..4096]).await, vec![COMPLETE; 4096]);

    // The bound is generous, so the plans are asked for themselves: none of
    // those lookups read the index the segments' rows are found by. The
    // counters are all flushed once the server's connections have closed.
    served.server.shutdown().await;
    let read = served
        .store
        .sql()
        .await
        .query_one(
            "SELECT i.idx_tup_read, t.seq_tup_read
             FROM pg_stat_user_indexes i JOIN pg_stat_user_tables t USING (relid)
             WHERE i.indexrelname = 'objects_by_segment'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (read.get::<_, i64>(0), read.get::<_, i64>(1)),
        (0, 0),
        "lookups by id read through the segment index, or the whole table"
    );
}

/// What a call is refused for that can be told before it stores anything is
/// told then, and what it fails on later leaves what came before. Both stores
/// answer alike.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_call_keeps_the_same_in_both_stores() {
    const ADMIN: &str = "reef_0000000000000004_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let memory = MemoryStore::builder()
        .token(ADMIN, Scope::Admin)
        .start()
        .await
        .unwrap();
    let endpoint = memory.endpoint();
    let address = endpoint.url.trim_start_matches("https://").parse().unwrap();
    let channel = client::connect(address, &endpoint.pin).await.unwrap();
    let repo = client::create(&channel, ADMIN, "memory")
        .await
        .unwrap()
        .repository
        .unwrap()
        .id;
    let stores = [
        (
            served.channel.clone(),
            served.token.clone(),
            served.repo.clone(),
        ),
        (channel, ADMIN.to_owned(), repo),
    ];

    let large = large_commit('a');
    let other = large_commit('b');
    let [first, second, third] = [b"first".as_slice(), b"second", b"third"].map(blob);
    let resized = |offset: usize, by: u64| v1::ObjectPart {
        size: large.1.len() as u64 + by,
        ..part(&large, offset)
    };
    let mut wrong = part(&large, PART);
    wrong.data[0] ^= 1;
    let mut answers = Vec::new();
    for (channel, token, repo) in &stores {
        let put = async |objects: &[&Encoded], parts: Vec<v1::ObjectPart>| {
            let objects = objects.iter().map(|(_, bytes)| bytes.clone()).collect();
            client::put(channel, token, repo, objects, parts)
                .await
                .map(|_| ())
                .map_err(|status| detail(&status).reason)
        };
        let states = async |ids: &[ObjectId]| {
            client::check(channel, token, repo, ids)
                .await
                .unwrap()
                .states
        };
        assert_eq!(put(&[], vec![part(&large, 0)]).await, Ok(()));
        // A size that differs from the upload's, then two of one object that
        // differ: nothing of either call is stored.
        let against_upload = put(&[&first], vec![resized(0, 1)]).await;
        let within_call = put(
            &[&second],
            vec![part(&other, 0), {
                let mut longer = part(&other, 0);
                longer.size += 1;
                longer
            }],
        )
        .await;
        // Found only once assembled: what came before stays.
        let at_completion = put(&[&third], vec![wrong.clone()]).await;
        answers.push((
            against_upload,
            within_call,
            at_completion,
            states(&[first.0, second.0, third.0, large.0, other.0]).await,
        ));
    }
    let invalid = Err(reef_api::error::OBJECT_INVALID.to_owned());
    assert_eq!(
        answers[0],
        (
            invalid.clone(),
            invalid.clone(),
            invalid,
            vec![MISSING, MISSING, COMPLETE, MISSING, MISSING],
        )
    );
    assert_eq!(answers[0], answers[1]);
    memory.shutdown().await;
}

/// The object a call assembles is not read back from the bucket to be walked.
#[tokio::test(flavor = "multi_thread")]
async fn an_assembled_object_is_not_read_back() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let absent = commit(ObjectId::ROOT_COMMIT, ObjectId::EMPTY_TREE, "absent");
    let large = commit(absent.0, ObjectId::EMPTY_TREE, &"x".repeat(PART + 10));
    served.put_part(&served.token, part(&large, 0)).await;
    for _ in 0..3 {
        served.faults.fail(KeyMatch::Segments, FailPoint::Get);
    }
    let done = served.put_part(&served.token, part(&large, PART)).await;
    assert_eq!(done.state, PRESENT);
}

/// The budget of a walk is on what lies below what was asked about.
#[tokio::test(flavor = "multi_thread")]
async fn a_walk_reads_only_so_many_objects_below_what_is_asked() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let links: Vec<Encoded> = (0..10_001_u32)
        .map(|at| encode(&Object::Symlink(&at.to_le_bytes())))
        .collect();
    let names: Vec<String> = (0..links.len()).map(|at| format!("{at:06}")).collect();
    let entries = names
        .iter()
        .zip(&links)
        .map(|(name, (id, _))| Entry {
            name,
            value: EntryValue::Symlink(*id),
            git_mode: None,
        })
        .collect();
    let root = encode(&Object::Tree(Tree { entries }));
    served.put(&[&root]).await;
    for some in links.chunks(4096) {
        served.put(&some.iter().collect::<Vec<_>>()).await;
    }
    assert_eq!(served.check(&[root.0]).await, [PRESENT]);
}

/// How many large objects one replica assembles at once.
const ASSEMBLIES: usize = 2;

#[tokio::test(flavor = "multi_thread")]
async fn only_so_many_objects_are_assembled_at_once() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let large: Vec<Encoded> = ('a'..).take(ASSEMBLIES + 1).map(large_commit).collect();
    for object in &large {
        served.put_part(&served.token, part(object, 0)).await;
    }
    for _ in 0..ASSEMBLIES {
        served.faults.fail(
            KeyMatch::LargerThan(PART as u64),
            FailPoint::Stall(Duration::from_secs(3)),
        );
    }
    let held: Vec<_> = large[..ASSEMBLIES]
        .iter()
        .map(|object| spawn_put(&served, &[], vec![part(object, PART)]))
        .collect();
    until("every place is taken", async || {
        served
            .count("SELECT count(*) FROM segments WHERE state = 0")
            .await
            == ASSEMBLIES as i64
    })
    .await;
    let refused = client::put(
        &served.channel,
        &served.token,
        &served.repo,
        Vec::new(),
        vec![part(&large[ASSEMBLIES], PART)],
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
    assert_eq!(detail(&refused).metadata["limit"], "assemblies");
    for put in held {
        assert_eq!(put.await.unwrap().unwrap().parts[0].state, COMPLETE);
    }
    let done = served
        .put_part(&served.token, part(&large[ASSEMBLIES], PART))
        .await;
    assert_eq!(done.state, COMPLETE);
    let text = metrics(&served).await;
    assert!(
        text.contains("reef_store_resource_refusals_total{limit=\"assemblies\"} 1\n"),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "reef_store_objects_stored_total {}\n",
            ASSEMBLIES + 1
        )),
        "{text}"
    );
}

/// A commit goes on when its caller hangs up, and holds the object it
/// assembled, so the place for an assembly is not free before it ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_that_hangs_up_keeps_its_assembly_s_place() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let large: Vec<Encoded> = ('a'..).take(ASSEMBLIES + 1).map(large_commit).collect();
    for object in &large {
        served.put_part(&served.token, part(object, 0)).await;
    }
    for _ in 0..ASSEMBLIES {
        served.faults.fail(
            KeyMatch::LargerThan(PART as u64),
            FailPoint::Stall(Duration::from_secs(1)),
        );
    }
    let calls: Vec<_> = large[..ASSEMBLIES]
        .iter()
        .map(|object| spawn_put(&served, &[], vec![part(object, PART)]))
        .collect();
    until("every place is taken", async || {
        served
            .count("SELECT count(*) FROM segments WHERE state = 0")
            .await
            == ASSEMBLIES as i64
    })
    .await;
    // While their segments are written: each commit then waits for its
    // upload's row, which the last upload's is not one of.
    let holder = served.store.sql().await;
    let last = &large[ASSEMBLIES].0;
    holder.batch_execute("BEGIN").await.unwrap();
    holder
        .execute(
            "SELECT FROM partial_uploads WHERE object_id <> $1 FOR UPDATE",
            &[&last.as_bytes().as_slice()],
        )
        .await
        .unwrap();
    until("every commit waits", async || {
        served
            .count(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .await
            == ASSEMBLIES as i64
    })
    .await;
    for call in calls {
        call.abort();
    }
    // The server hears of it. The commits wait for 2 s.
    sleep(Duration::from_millis(200)).await;
    let refused = client::put(
        &served.channel,
        &served.token,
        &served.repo,
        Vec::new(),
        vec![part(&large[ASSEMBLIES], PART)],
    )
    .await
    .unwrap_err();
    assert_eq!(detail(&refused).metadata["limit"], "assemblies");
}

/// What a call assembled it holds until it has walked it, so the place is not
/// free while that walk waits on the bucket.
#[tokio::test(flavor = "multi_thread")]
async fn an_assembled_object_keeps_its_place_until_it_is_walked() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    // Each commit names a tree stored before its blob, which a walk reads.
    let mut large = Vec::new();
    for at in 0..=ASSEMBLIES {
        let dir = tree(&[(blob(&at.to_le_bytes()).0, 8)]);
        served.put(&[&dir]).await;
        large.push(commit(
            ObjectId::ROOT_COMMIT,
            dir.0,
            &"x".repeat(PART + PART / 2),
        ));
    }
    for object in &large {
        served.put_part(&served.token, part(object, 0)).await;
    }
    for _ in 0..ASSEMBLIES {
        served.faults.fail(
            KeyMatch::LargerThan(PART as u64),
            FailPoint::Stall(Duration::from_secs(1)),
        );
    }
    let calls: Vec<_> = large[..ASSEMBLIES]
        .iter()
        .map(|object| spawn_put(&served, &[], vec![part(object, PART)]))
        .collect();
    until("every place is taken", async || {
        served
            .count("SELECT count(*) FROM segments WHERE state = 0")
            .await
            == ASSEMBLIES as i64
    })
    .await;
    // The commits wait, so that the segments are written before a walk reads.
    let holder = served.store.sql().await;
    let last = &large[ASSEMBLIES].0;
    holder.batch_execute("BEGIN").await.unwrap();
    holder
        .execute(
            "SELECT FROM partial_uploads WHERE object_id <> $1 FOR UPDATE",
            &[&last.as_bytes().as_slice()],
        )
        .await
        .unwrap();
    until("every commit waits", async || {
        served
            .count(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .await
            == ASSEMBLIES as i64
    })
    .await;
    for _ in 0..ASSEMBLIES {
        served
            .faults
            .fail(KeyMatch::Segments, FailPoint::Stall(Duration::from_secs(5)));
    }
    holder.batch_execute("ROLLBACK").await.unwrap();
    until("the commits", async || {
        served
            .count("SELECT count(*) FROM objects WHERE size > 1048576")
            .await
            == ASSEMBLIES as i64
    })
    .await;
    let refused = client::put(
        &served.channel,
        &served.token,
        &served.repo,
        Vec::new(),
        vec![part(&large[ASSEMBLIES], PART)],
    )
    .await
    .unwrap_err();
    assert_eq!(detail(&refused).metadata["limit"], "assemblies");
    for call in calls {
        assert_eq!(call.await.unwrap().unwrap().parts[0].state, PRESENT);
    }
}

/// A call's large objects are assembled one after another, in one place.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_ends_several_large_objects_takes_one_place() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    // Each names a parent nobody stored, so each stays to be walked.
    let absent = commit(ObjectId::ROOT_COMMIT, ObjectId::EMPTY_TREE, "absent");
    let large: Vec<Encoded> = ('a'..)
        .take(ASSEMBLIES + 1)
        .map(|fill| {
            let description = String::from(fill).repeat(PART + PART / 2);
            commit(absent.0, ObjectId::EMPTY_TREE, &description)
        })
        .collect();
    for object in &large {
        served.put_part(&served.token, part(object, 0)).await;
    }
    let lasts = large.iter().map(|object| part(object, PART)).collect();
    let done = client::put(
        &served.channel,
        &served.token,
        &served.repo,
        Vec::new(),
        lasts,
    )
    .await
    .unwrap();
    let states: Vec<i32> = done.parts.iter().map(|part| part.state).collect();
    assert_eq!(states, vec![PRESENT; ASSEMBLIES + 1]);
}

/// The object a call assembled is hashed although the caller hung up, and the
/// place is held while it is.
#[test]
fn an_object_being_hashed_keeps_its_assembly_s_place() {
    // One thread for what blocks, which the test takes, so that a hash waits
    // for it for as long as the test likes.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let Some(services) = TestServices::from_env() else {
            return;
        };
        let served = Served::start(&services).await;
        let large: Vec<Encoded> = ('a'..).take(ASSEMBLIES + 1).map(large_commit).collect();
        for object in &large {
            served.put_part(&served.token, part(object, 0)).await;
        }
        let waiting = async |count: usize| {
            let count = i64::try_from(count).unwrap();
            until("the calls wait on locks", async || {
                served
                    .count(
                        "SELECT count(*) FROM pg_stat_activity
                         WHERE datname = current_database() AND wait_event_type = 'Lock'",
                    )
                    .await
                    == count
            })
            .await;
        };
        // The assembling calls wait to read their parts, and the last call
        // for its upload's row, which comes before it asks for a place.
        let parts = served.store.sql().await;
        parts
            .batch_execute("BEGIN; LOCK TABLE partial_parts IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        let row = served.store.sql().await;
        let last = &large[ASSEMBLIES];
        row.batch_execute("BEGIN").await.unwrap();
        row.execute(
            "SELECT FROM partial_uploads WHERE object_id = $1 FOR UPDATE",
            &[&last.0.as_bytes().as_slice()],
        )
        .await
        .unwrap();
        let calls: Vec<_> = large[..ASSEMBLIES]
            .iter()
            .map(|object| spawn_put(&served, &[], vec![part(object, PART)]))
            .collect();
        waiting(ASSEMBLIES).await;
        let late = spawn_put(&served, &[], vec![part(last, PART)]);
        waiting(ASSEMBLIES + 1).await;

        let (release, held) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || held.recv());
        parts.batch_execute("ROLLBACK").await.unwrap();
        waiting(1).await;
        // The parts are read, and each hash is in the thread's queue.
        sleep(Duration::from_millis(300)).await;
        for call in calls {
            call.abort();
        }
        sleep(Duration::from_millis(300)).await;
        row.batch_execute("ROLLBACK").await.unwrap();
        let refused = timeout(Duration::from_secs(5), late).await;
        release.send(()).unwrap();
        blocker.await.unwrap().unwrap();
        let refused = refused.expect("an answer").unwrap().unwrap_err();
        assert_eq!(detail(&refused).metadata["limit"], "assemblies");
    });
}

/// `CheckObjects` and `PutObjects` take one of a repository's places for
/// writes each.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_takes_only_so_many_writes_at_once() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let one_write = Timings {
        writes_per_repository: 1,
        ..Timings::default()
    };
    let served = Served::timed(store, one_write).await;
    served
        .faults
        .fail(KeyMatch::Segments, FailPoint::Stall(Duration::from_secs(3)));
    let a = blob(b"a");
    let held = spawn_put(&served, &[&a], Vec::new());
    until("the pending row", async || {
        served.count("SELECT count(*) FROM segments").await == 1
    })
    .await;
    let check = client::check(&served.channel, &served.token, &served.repo, &[a.0]).await;
    let put = served.try_put(&served.token, &[&blob(b"b")]).await;
    for refused in [check.unwrap_err(), put.unwrap_err()] {
        assert_eq!(detail(&refused).metadata["limit"], "writes_per_repository");
    }
    held.await.unwrap().unwrap();
}

/// A tree too wide for a walk is flagged only by what the completing call
/// knows of its children. That call sets the flag on the row of another
/// caller's, who got there before the children did.
#[tokio::test(flavor = "multi_thread")]
async fn a_wide_tree_that_another_upload_stored_first_is_still_flagged() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let other = client::token(&served.store.config, Scope::Write).await;
    until("the second token", async || {
        client::check(&served.channel, &other, &served.repo, &[])
            .await
            .is_ok()
    })
    .await;
    // More children than a walk reads, in a tree large enough to go in parts.
    let blobs: Vec<Encoded> = (0..25_000_u32).map(|at| blob(&at.to_le_bytes())).collect();
    let files: Vec<(ObjectId, u64)> = blobs.iter().map(|(id, _)| (*id, 4)).collect();
    let wide = tree(&files);
    assert!(wide.1.len() > PART && wide.1.len() <= 2 * PART);
    let first = || part(&wide, 0);
    let last = || part(&wide, PART);
    served.put_part(&served.token, first()).await;
    served.put_part(&other, first()).await;
    served
        .faults
        .fail(KeyMatch::Segments, FailPoint::Stall(Duration::from_secs(8)));
    let stalled = spawn_put(&served, &[], vec![last()]);
    until("the pending row", async || {
        served
            .count("SELECT count(*) FROM segments WHERE state = 0")
            .await
            == 1
    })
    .await;
    assert_eq!(served.put_part(&other, last()).await.state, PRESENT);
    for some in blobs.chunks(4096) {
        served.put(&some.iter().collect::<Vec<_>>()).await;
    }
    assert_eq!(stalled.await.unwrap().unwrap().parts[0].state, COMPLETE);
    assert_eq!(served.check(&[wide.0]).await, [COMPLETE]);
}

/// A write that waits for the fence judges what has expired by the clock it
/// reads once it holds it.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_that_waited_for_the_fence_records_what_expired_meanwhile() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a");
    served.put(&[&a]).await;
    let window = served
        .count("SELECT retention_window_secs FROM store_meta")
        .await;
    // Ten minutes before it expires: not yet about to.
    let nearly = Duration::from_secs(window.unsigned_abs()).saturating_sub(Duration::from_mins(10));
    served.advance(nearly).await;
    let held = served
        .store
        .hold("SELECT pg_advisory_xact_lock(repo_id) FROM repositories")
        .await;
    let (channel, token, repo) = (
        served.channel.clone(),
        served.token.clone(),
        served.repo.clone(),
    );
    let check = tokio::spawn(async move { client::check(&channel, &token, &repo, &[a.0]).await });
    until("the write waits", async || {
        served
            .count(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event = 'advisory'",
            )
            .await
            == 1
    })
    .await;
    served.clock.advance(Duration::from_mins(20));
    served.server.store().hooks().poll().await;
    held.rollback().await;
    check.await.unwrap().unwrap();
    assert_eq!(
        resurrected(&served).await,
        HashSet::from([a.0.as_bytes().to_vec()])
    );
}

/// The collector takes a repository's fence alone, so every write takes it
/// shared.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_waits_for_the_holder_of_the_fence() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a");
    served.put(&[&a]).await;
    let held = served
        .store
        .hold("SELECT pg_advisory_xact_lock(repo_id) FROM repositories")
        .await;
    let check = client::check(&served.channel, &served.token, &served.repo, &[a.0]).await;
    let put = served.try_put(&served.token, &[&blob(b"b")]).await;
    let part = client::put(
        &served.channel,
        &served.token,
        &served.repo,
        Vec::new(),
        vec![part(&large_commit('a'), 0)],
    )
    .await;
    for refused in [check.unwrap_err(), put.unwrap_err(), part.unwrap_err()] {
        assert_eq!(refused.code(), tonic::Code::Unavailable, "{refused:?}");
    }
    held.rollback().await;
    served.check(&[a.0]).await;
}

/// A replica whose lease ends while a segment waits to be sent does not send
/// it.
#[tokio::test(flavor = "multi_thread")]
async fn a_segment_is_not_put_once_the_lease_is_gone() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let mut by_hand = Timings::default();
    by_hand.replica.background = false;
    let served = Served::timed(store, by_hand).await;
    // Two attempts fail, 100 ms and 400 ms before the next.
    for _ in 0..2 {
        served.faults.fail(KeyMatch::Segments, FailPoint::Put);
    }
    let a = blob(b"a");
    let put = spawn_put(&served, &[&a], Vec::new());
    until("the pending row", async || {
        served.count("SELECT count(*) FROM segments").await == 1
    })
    .await;
    served.clock.advance(Duration::from_secs(31));
    let refused = put.await.unwrap().unwrap_err();
    assert_eq!(support::store::cause(&refused), "not_owner");
    let segment: String = served
        .sql()
        .await
        .query_one("SELECT encode(segment_id, 'hex') FROM segments", &[])
        .await
        .unwrap()
        .get(0);
    let name = format!("r/{}/s/{segment}", served.repo);
    assert_eq!(served.store.object(&name).await, None);
}

/// Stalls the next segment's PUT, starts a call, and returns once its pending
/// row is committed.
async fn held_at_its_put(
    served: &Served,
    objects: &[&Encoded],
    parts: Vec<v1::ObjectPart>,
) -> tokio::task::JoinHandle<Result<v1::PutObjectsResponse, tonic::Status>> {
    served
        .faults
        .fail(KeyMatch::Segments, FailPoint::Stall(Duration::from_secs(2)));
    let call = spawn_put(served, objects, parts);
    until("the pending row", async || {
        served
            .count("SELECT count(*) FROM segments WHERE state = 0")
            .await
            == 1
    })
    .await;
    call
}

#[tokio::test(flavor = "multi_thread")]
async fn a_row_collected_meanwhile_is_stored_again() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a");
    let b = blob(b"b");
    served.put(&[&a]).await;
    let call = held_at_its_put(&served, &[&a, &b], Vec::new()).await;
    served
        .sql()
        .await
        .batch_execute(
            "DELETE FROM objects;
             UPDATE segments SET state = 2, live = 0, live_bytes = 0, dead_at = now()
             WHERE state = 1",
        )
        .await
        .unwrap();
    assert_eq!(call.await.unwrap().unwrap().states, [COMPLETE; 2]);
    assert_eq!(served.check(&[a.0, b.0]).await, [COMPLETE; 2]);
}

/// Without its pending row nothing says the bytes are still there.
#[tokio::test(flavor = "multi_thread")]
async fn a_segment_no_longer_pending_is_not_committed() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a");
    let call = held_at_its_put(&served, &[&a], Vec::new()).await;
    served
        .sql()
        .await
        .batch_execute("UPDATE segments SET state = 2, dead_at = now() WHERE state = 0")
        .await
        .unwrap();
    let refused = call.await.unwrap().unwrap_err();
    assert_eq!(refused.code(), tonic::Code::Unavailable, "{refused:?}");
    assert_eq!(served.check(&[a.0]).await, [MISSING]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_completion_whose_upload_went_meanwhile_stores_nothing() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let large = large_commit('a');
    served.put_part(&served.token, part(&large, 0)).await;
    let call = held_at_its_put(&served, &[], vec![part(&large, PART)]).await;
    served
        .sql()
        .await
        .batch_execute("DELETE FROM partial_uploads")
        .await
        .unwrap();
    let result = call.await.unwrap().unwrap().parts.remove(0);
    assert_eq!((result.received, result.state), (0, 0));
    assert_eq!(served.check(&[large.0]).await, [MISSING]);
}

/// A part keeps what it names: the object held, the upload it asks about and
/// the one it adds to.
#[tokio::test(flavor = "multi_thread")]
async fn each_part_keeps_what_it_names() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let held = large_commit('a');
    put_in_parts(&served, &held).await;
    // Three parts, so that one can be appended later.
    let growing = commit(
        ObjectId::ROOT_COMMIT,
        ObjectId::EMPTY_TREE,
        &"y".repeat(2 * PART + 10),
    );
    served.put_part(&served.token, part(&growing, 0)).await;
    let sql = served.sql().await;
    let until_of = async |table: &str| {
        sql.query_one(
            &format!("SELECT extract(epoch FROM max(retained_until))::float8 FROM {table}"),
            &[],
        )
        .await
        .unwrap()
        .get::<_, f64>(0)
    };
    let probe = v1::ObjectPart {
        data: Vec::new(),
        ..part(&growing, 0)
    };
    for (named, table) in [
        (part(&held, 0), "objects"),
        (probe, "partial_uploads"),
        (part(&growing, PART), "partial_uploads"),
    ] {
        let window = served.expire().await;
        let before = until_of(table).await;
        served.put_part(&served.token, named).await;
        let after = until_of(table).await;
        assert!(
            after - before > window.as_secs_f64() * 0.9,
            "{table}: {before} to {after}"
        );
    }
}

/// What expires within the margin may be in a collection that began by a clock
/// ahead of this one.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_about_to_expire_is_recorded_as_revived() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let a = blob(b"a");
    served.put(&[&a]).await;
    let window = served
        .count("SELECT retention_window_secs FROM store_meta")
        .await;
    let nearly = Duration::from_secs(window.unsigned_abs()).saturating_sub(Duration::from_mins(2));
    served.advance(nearly).await;
    served.check(&[a.0]).await;
    assert_eq!(
        resurrected(&served).await,
        HashSet::from([a.0.as_bytes().to_vec()])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expired_staging_push_counts_against_the_quota() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::new(&services).await;
    store.config.quota.unanchored_objects = 5;
    store.init().await;
    let served = Served::with(store).await;
    let sql = served.sql().await;
    sql.batch_execute(
        "INSERT INTO staging_pushes (repo_id, bookmark, objects, tip, last_step_at)
         SELECT repo_id, 'reef/push/x', 5, sha256('x'), now() FROM repositories",
    )
    .await
    .unwrap();
    served.put(&[&blob(b"a")]).await;
    sql.batch_execute("UPDATE staging_pushes SET expired_at = now()")
        .await
        .unwrap();
    let refused = served
        .try_put(&served.token, &[&blob(b"b")])
        .await
        .unwrap_err();
    assert_eq!(detail(&refused).metadata["limit"], "unanchored_objects");
    let text = metrics(&served).await;
    assert!(
        text.contains("reef_store_resource_refusals_total{limit=\"unanchored_objects\"} 1\n"),
        "{text}"
    );
}

/// No metric names a repository, so the log says which one a quota refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_quota_refusal_names_the_repository_in_the_log() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let mut store = TestStore::new(&services).await;
    store.config.quota.unanchored_objects = 1;
    store.init().await;
    let admin = client::token(&store.config, Scope::Admin).await;
    let binary = support::serve::Served::start(&store).await;
    let channel = binary.connect().await.unwrap();
    let mut repo = String::new();
    until("creates", async || {
        match client::create(&channel, &admin, "objects").await {
            Ok(made) => {
                repo = made.repository.unwrap().id;
                true
            }
            Err(_) => false,
        }
    })
    .await;
    let put = async |object: Encoded| {
        client::put(&channel, &admin, &repo, vec![object.1], Vec::new()).await
    };
    put(blob(b"a")).await.unwrap();
    put(blob(b"b")).await.unwrap_err();
    let said = binary
        .logs("the refusal", |event| {
            event["message"] == "refusing at a bound"
        })
        .await;
    assert_eq!(said["limit"], "unanchored_objects");
    assert_eq!(said["repository_id"], repo.as_str());
}
