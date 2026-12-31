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
use reef_objects::{Commit, Entry, EntryValue, Object, ObjectId, Person, Tree};
use reef_store::bucket::fault::{FailPoint, FaultBucket, KeyMatch};
use reef_store::testing::{ManualClock, Timings};
use reef_store::{Seams, Server, ServerHandle};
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
        let faults = store.faults();
        let clock = Arc::new(ManualClock::default());
        let admin = client::token(&store.config, Scope::Admin).await;
        let token = client::token(&store.config, Scope::Write).await;
        let mut seams = Seams::default();
        seams.bucket = Some(faults.clone());
        seams.clock = clock.clone();
        let timings = Timings {
            token_poll: Duration::from_millis(100),
            ..Timings::default()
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
    let trees: Vec<Encoded> = (0..36)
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
    for round in 0..200 {
        // A fresh window each round, overlapping the last.
        let window = &pool[round * 5..round * 5 + 40];
        let calls = (0..16).map(|_| {
            let mut ids: Vec<Vec<u8>> = window.iter().map(|(_, bytes)| bytes.clone()).collect();
            ids.shuffle(&mut rng);
            ids.truncate(30);
            client::put(
                &served.channel,
                &served.token,
                &served.repo,
                ids,
                Vec::new(),
            )
        });
        for answer in futures::future::join_all(calls).await {
            answer.unwrap_or_else(|status| panic!("round {round}: {status:?}"));
        }
    }
    assert_eq!(served.usage().await, served.recount().await);
    assert_eq!(
        served
            .count("SELECT count(*) FROM segments WHERE state = 0")
            .await,
        0
    );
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
    let child = blob(&a.1[2..]);
    assert_eq!(child.0, ObjectId::of(&child.1));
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
