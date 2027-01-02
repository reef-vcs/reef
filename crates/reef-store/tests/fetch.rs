//! `FetchObjects` and `FetchCommits` against a served store: what a stream
//! carries beside what `MemoryStore` sends, what it leaves out, and what ends
//! it (ADR 0127 decision 8; ADR 0129 decisions 5, 9 and 13).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use hyper_util::rt::TokioIo;
use reef_api::store::auth::{AuthError, Authorizer, Caller, Resource, Scope, ScopeAuthorizer};
use reef_api::store::v1;
use reef_api::store::v1::object_service_client::ObjectServiceClient;
use reef_api::v1::Access;
use reef_client::remote::{RemoteUrl, tls_connect};
use reef_objects::{Commit, Entry, EntryValue, Object, ObjectId, Person, Tree};
use reef_store::bucket::fault::{FailPoint, FaultBucket, KeyMatch};
use reef_store::bucket::{Bucket, BucketError, Condition, Key, List, ListPage, Put};
use reef_store::clock::SystemClock;
use reef_store::testing::{ManualClock, Timings};
use reef_store::{Seams, Server, ServerHandle};
use reef_store_core::fetch::{ResumeTokens, validate_fetch_objects};
use reef_store_testing::MemoryStore;
use support::TestServices;
use support::client;
use support::store::{TestStore, until};
use tokio::time::{sleep, timeout};
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Status, Streaming};
use tower::service_fn;

const PART: usize = 1 << 20;
const FILES: i32 = v1::Closure::Files as i32;
const TREES: i32 = v1::Closure::Trees as i32;
const EXACT: i32 = v1::Closure::Unspecified as i32;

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

fn file(object: &Encoded) -> EntryValue<'static> {
    EntryValue::File {
        id: object.0,
        executable: false,
        size: object.1.len() as u64,
    }
}

fn tree(entries: &[(&str, EntryValue<'_>)]) -> Encoded {
    let entries = entries
        .iter()
        .map(|(name, value)| Entry {
            name,
            value: value.clone(),
            git_mode: None,
        })
        .collect();
    encode(&Object::Tree(Tree { entries }))
}

fn commit(parents: &[ObjectId], tree: ObjectId, description: &str) -> Encoded {
    let person = Person {
        name: "A Test",
        email: "test@example.test",
        millis: 1_700_000_000_000,
        tz_minutes: 0,
    };
    encode(&Object::Commit(Commit {
        parents: parents.to_vec(),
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

fn raw(ids: &[ObjectId]) -> Vec<Vec<u8>> {
    ids.iter().map(|id| id.as_bytes().to_vec()).collect()
}

fn objects_request(
    repository: &str,
    ids: &[ObjectId],
    closure: i32,
    prefixes: &[&str],
    haves: &[ObjectId],
) -> v1::FetchObjectsRequest {
    v1::FetchObjectsRequest {
        repository: repository.to_owned(),
        ids: raw(ids),
        closure,
        path_prefixes: prefixes.iter().map(|&prefix| prefix.to_owned()).collect(),
        have_ids: raw(haves),
        resume_token: String::new(),
    }
}

fn commits_request(
    repository: &str,
    wants: &[ObjectId],
    haves: &[ObjectId],
) -> v1::FetchCommitsRequest {
    v1::FetchCommitsRequest {
        repository: repository.to_owned(),
        want_ids: raw(wants),
        have_ids: raw(haves),
        resume_token: String::new(),
    }
}

/// Every frame of a stream, or the status that ended it.
async fn drain<T>(stream: Result<tonic::Response<Streaming<T>>, Status>) -> Result<Vec<T>, Status> {
    let mut stream = stream?.into_inner();
    let mut frames = Vec::new();
    while let Some(frame) = stream.message().await? {
        frames.push(frame);
    }
    Ok(frames)
}

/// One store, one repository of it, and a token that reads and writes it.
struct At {
    channel: Channel,
    token: String,
    repo: String,
}

impl At {
    fn client(&self) -> ObjectServiceClient<Channel> {
        ObjectServiceClient::new(self.channel.clone())
    }

    async fn put(&self, objects: &[&Encoded]) {
        for object in objects.chunks(2) {
            let bytes = object.iter().map(|(_, bytes)| bytes.clone()).collect();
            client::put(&self.channel, &self.token, &self.repo, bytes, Vec::new())
                .await
                .unwrap();
        }
    }

    async fn put_large(&self, object: &Encoded) {
        let (id, bytes) = object;
        for offset in (0..bytes.len()).step_by(PART) {
            let part = v1::ObjectPart {
                id: id.as_bytes().to_vec(),
                size: bytes.len() as u64,
                offset: offset as u64,
                data: bytes[offset..bytes.len().min(offset + PART)].to_vec(),
                complete: false,
            };
            client::put(
                &self.channel,
                &self.token,
                &self.repo,
                Vec::new(),
                vec![part],
            )
            .await
            .unwrap();
        }
    }

    async fn objects(
        &self,
        request: v1::FetchObjectsRequest,
    ) -> Result<Vec<v1::FetchObjectsResponse>, Status> {
        let request = client::request(request, &self.token);
        drain(self.client().fetch_objects(request).await).await
    }

    async fn commits(
        &self,
        request: v1::FetchCommitsRequest,
    ) -> Result<Vec<v1::FetchCommitsResponse>, Status> {
        let request = client::request(request, &self.token);
        drain(self.client().fetch_commits(request).await).await
    }
}

struct Served {
    store: TestStore,
    server: ServerHandle,
    admin: String,
    /// `read` tokens beside the one of `at`.
    readers: Vec<String>,
    faults: Arc<FaultBucket>,
    clock: Arc<ManualClock>,
    at: At,
}

impl Served {
    async fn start(services: &TestServices) -> Self {
        Self::timed(services, Timings::default()).await
    }

    async fn timed(services: &TestServices, timings: Timings) -> Self {
        Self::with(services, timings, |_| {}).await
    }

    async fn with(
        services: &TestServices,
        timings: Timings,
        change: impl FnOnce(&mut Seams),
    ) -> Self {
        let store = TestStore::start(services).await;
        let clock = Arc::new(ManualClock::default());
        let faults = store.faults();
        let admin = client::token(&store.config, Scope::Admin).await;
        let token = client::token(&store.config, Scope::Write).await;
        let mut readers = Vec::new();
        for _ in 0..4 {
            readers.push(client::token(&store.config, Scope::Read).await);
        }
        let mut seams = Seams::default().with_timings(timings);
        seams.clock = clock.clone();
        seams.bucket = Some(faults.clone());
        change(&mut seams);
        let server = Server::start(&store.config, seams).await.unwrap();
        server.store().hooks().poll().await;
        let channel = client::connect(server.api_addr(), &server.pin())
            .await
            .unwrap();
        let repo = client::create(&channel, &admin, "fetched")
            .await
            .unwrap()
            .repository
            .unwrap()
            .id;
        let at = At {
            channel,
            token,
            repo,
        };
        Self {
            store,
            server,
            admin,
            readers,
            faults,
            clock,
            at,
        }
    }

    async fn corrupt(&self, id: ObjectId) {
        self.store.corrupt(&self.at.repo, id).await;
    }

    /// The ops port's metrics text.
    async fn metrics(&self) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut stream = tokio::net::TcpStream::connect(self.server.ops_addr())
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
}

/// [`ScopeAuthorizer`], until it is told to allow nothing on a repository.
struct Allowed(AtomicBool);

impl Authorizer for Allowed {
    fn allow(
        &self,
        caller: &Caller,
        resource: Resource<'_>,
        access: Access,
        method: &str,
    ) -> Result<(), AuthError> {
        if !self.0.load(Ordering::Relaxed) && matches!(resource, Resource::Repository(_)) {
            return Err(AuthError::Denied {
                method: method.to_owned(),
                access,
                scope: caller.scope,
            });
        }
        ScopeAuthorizer.allow(caller, resource, access, method)
    }
}

const ADMIN: &str = "reef_0000000000000004_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

async fn memory() -> (MemoryStore, At) {
    let store = MemoryStore::builder()
        .token(ADMIN, Scope::Admin)
        .start()
        .await
        .unwrap();
    let endpoint = store.endpoint();
    let address = endpoint.url.trim_start_matches("https://").parse().unwrap();
    let channel = client::connect(address, &endpoint.pin).await.unwrap();
    let repo = client::create(&channel, ADMIN, "memory")
        .await
        .unwrap()
        .repository
        .unwrap()
        .id;
    let at = At {
        channel,
        token: ADMIN.to_owned(),
        repo,
    };
    (store, at)
}

/// A stream's content, whatever frames it came in: each object with its
/// `complete` flag, the ids missing, and the haves unknown.
#[derive(Debug, PartialEq, Eq)]
struct Content {
    objects: Vec<(Vec<u8>, bool)>,
    missing: Vec<Vec<u8>>,
    unknown_haves: Vec<Vec<u8>>,
}

struct Frame<'a> {
    objects: &'a [Vec<u8>],
    complete: &'a [bool],
    parts: &'a [v1::ObjectPart],
    missing: &'a [Vec<u8>],
    done: bool,
}

fn content<'a>(frames: impl IntoIterator<Item = Frame<'a>>) -> Content {
    let mut content = Content {
        objects: Vec::new(),
        missing: Vec::new(),
        unknown_haves: Vec::new(),
    };
    let mut large = Vec::new();
    let mut ended = false;
    for frame in frames {
        assert!(!ended, "a frame after the one that said done");
        ended = frame.done;
        assert_eq!(frame.objects.len(), frame.complete.len());
        assert!(frame.objects.iter().map(Vec::len).sum::<usize>() <= 3 * PART);
        content
            .objects
            .extend(frame.objects.iter().cloned().zip(frame.complete.to_vec()));
        content.missing.extend_from_slice(frame.missing);
        for part in frame.parts {
            assert_eq!(part.offset, large.len() as u64, "parts in order");
            large.extend_from_slice(&part.data);
            if large.len() as u64 == part.size {
                let whole = std::mem::take(&mut large);
                assert_eq!(ObjectId::of(&whole).as_bytes().as_slice(), part.id);
                content.objects.push((whole, part.complete));
            }
        }
    }
    assert!(ended, "the stream ended without done");
    content
}

fn of_objects(frames: &[v1::FetchObjectsResponse]) -> Content {
    content(frames.iter().map(|frame| Frame {
        objects: &frame.objects,
        complete: &frame.complete,
        parts: &frame.parts,
        missing: &frame.missing_ids,
        done: frame.done,
    }))
}

fn of_commits(frames: &[v1::FetchCommitsResponse]) -> Content {
    let mut content = content(frames.iter().map(|frame| Frame {
        objects: &frame.commits,
        complete: &frame.complete,
        parts: &frame.parts,
        missing: &frame.missing_ids,
        done: frame.done,
    }));
    for frame in frames {
        content
            .unknown_haves
            .extend_from_slice(&frame.unknown_have_ids);
    }
    content
}

/// A small history with what the walks treat apart: directories shared and
/// not, a file changed in one of them, a chunk list, a large tree that goes in
/// parts, a merge, and a file that was never stored.
struct History {
    /// Small objects, children before parents.
    small: Vec<Encoded>,
    large: Encoded,
    roots: [ObjectId; 2],
    commits: Vec<ObjectId>,
    absent: ObjectId,
}

fn history() -> History {
    let [a, b, c, changed] = [b"a".as_slice(), b"b", b"c", b"changed"].map(blob);
    let big = blob(&vec![7; 200 << 10]);
    let absent = blob(b"never stored");
    let chunk = encode(&Object::ChunkList(reef_objects::ChunkList {
        level: 0,
        total_size: 2,
        children: vec![(a.0, 1), (b.0, 1)],
    }));
    let shared = tree(&[("c", file(&c)), ("gone", file(&absent))]);
    let src = tree(&[("a", file(&a)), ("b", file(&b)), ("big", file(&big))]);
    let src_two = tree(&[("a", file(&changed)), ("b", file(&b)), ("big", file(&big))]);
    let root = tree(&[
        ("chunked", file(&chunk)),
        ("one", EntryValue::Tree(shared.0)),
        ("src", EntryValue::Tree(src.0)),
        ("two", EntryValue::Tree(shared.0)),
    ]);
    let root_two = tree(&[
        ("chunked", file(&chunk)),
        ("one", EntryValue::Tree(shared.0)),
        ("src", EntryValue::Tree(src_two.0)),
        ("two", EntryValue::Tree(shared.0)),
    ]);
    let names: Vec<String> = (0..30_000).map(|at| format!("f{at:06}")).collect();
    let many: Vec<(&str, EntryValue<'_>)> =
        names.iter().map(|name| (name.as_str(), file(&a))).collect();
    let large = tree(&many);
    assert!(large.1.len() > PART);

    let first = commit(&[ObjectId::ROOT_COMMIT], root.0, "first");
    let second = commit(&[first.0], root_two.0, "second");
    let side = commit(&[first.0], large.0, "side");
    let merge = commit(&[second.0, side.0], root_two.0, "merge");
    let commits = vec![first.0, second.0, side.0, merge.0];
    let roots = [root.0, root_two.0];
    History {
        small: vec![
            a, b, c, changed, big, chunk, shared, src, src_two, root, root_two, first, second,
            side, merge,
        ],
        large,
        roots,
        commits,
        absent: absent.0,
    }
}

impl History {
    async fn put(&self, at: &At) {
        let (commits, below): (Vec<&Encoded>, Vec<&Encoded>) = self
            .small
            .iter()
            .partition(|(id, _)| self.commits.contains(id));
        at.put(&below).await;
        at.put_large(&self.large).await;
        at.put(&commits).await;
    }

    fn object_requests(&self, repo: &str) -> Vec<v1::FetchObjectsRequest> {
        let [one, two] = self.roots;
        let request = |ids: &[ObjectId], closure, prefixes: &[&str], haves: &[ObjectId]| {
            objects_request(repo, ids, closure, prefixes, haves)
        };
        vec![
            request(&[two, self.absent, two, self.large.0], EXACT, &[], &[]),
            request(&[one], TREES, &[], &[]),
            request(&[one, two], FILES, &[], &[]),
            request(&[two], FILES, &[], &[one]),
            request(&[two, one], FILES, &[], &[one, self.absent]),
            request(&[two], TREES, &[], &[one]),
            request(&[one], FILES, &["src/a", "two/"], &[]),
            request(&[one], FILES, &["one/c"], &[]),
            request(&[one], FILES, &["sr", "src/a/b", "/src", ""], &[]),
            request(&[two], FILES, &["src"], &[one]),
            request(&[self.large.0], FILES, &[], &[]),
            request(&[self.absent, ObjectId::EMPTY_TREE], FILES, &[], &[]),
        ]
    }

    fn commit_requests(&self, repo: &str) -> Vec<v1::FetchCommitsRequest> {
        let [first, second, side, merge] = self.commits[..] else {
            unreachable!("four commits");
        };
        vec![
            commits_request(repo, &[merge], &[]),
            commits_request(repo, &[merge, second, self.absent], &[side, self.absent]),
            commits_request(repo, &[side], &[second]),
            commits_request(repo, &[first, self.roots[0]], &[]),
            commits_request(repo, &[merge], &[merge]),
        ]
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_served_store_sends_what_the_memory_store_sends() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let (memory_store, in_memory) = memory().await;
    let history = history();
    history.put(&served.at).await;
    history.put(&in_memory).await;

    let stores = [&served.at, &in_memory];
    for at in 0..history.object_requests("").len() {
        let mut answers = Vec::new();
        for store in stores {
            let request = history.object_requests(&store.repo).swap_remove(at);
            answers.push(of_objects(&store.objects(request).await.unwrap()));
        }
        assert_eq!(answers[0], answers[1], "FetchObjects request {at}");
    }
    for at in 0..history.commit_requests("").len() {
        let mut answers = Vec::new();
        for store in stores {
            let request = history.commit_requests(&store.repo).swap_remove(at);
            answers.push(of_commits(&store.commits(request).await.unwrap()));
        }
        assert_eq!(answers[0], answers[1], "FetchCommits request {at}");
    }
    memory_store.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_corrupt_bucket_object_is_listed_missing() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let blobs: Vec<Encoded> = (0..6_u8).map(|at| blob(&[at; 16])).collect();
    served.at.put(&blobs.iter().collect::<Vec<_>>()).await;
    let ids: Vec<ObjectId> = blobs.iter().map(|(id, _)| *id).collect();
    served.corrupt(ids[3]).await;

    let request = objects_request(&served.at.repo, &ids, EXACT, &[], &[]);
    let got = of_objects(&served.at.objects(request).await.unwrap());
    let sent: Vec<&Vec<u8>> = got.objects.iter().map(|(bytes, _)| bytes).collect();
    let expected: Vec<&Vec<u8>> = [0, 1, 2, 4, 5].map(|at| &blobs[at].1).to_vec();
    assert_eq!(sent, expected);
    assert_eq!(got.missing, raw(&ids[3..4]));
    let metrics = served.metrics().await;
    assert!(
        metrics.contains("reef_store_bucket_corrupt_total 1\n"),
        "{metrics}"
    );
}

/// A repository's fetch finds nothing of another's, and answers for another's
/// object as for one no repository has.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_never_finds_another_repository() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let other = client::create(&served.at.channel, &served.admin, "other")
        .await
        .unwrap()
        .repository
        .unwrap()
        .id;
    let history = history();
    history.put(&served.at).await;
    let [_, _, _, merge] = history.commits[..] else {
        unreachable!("four commits");
    };
    let root = history.roots[0];

    let request = objects_request(&other, &[root, history.absent], FILES, &[], &[]);
    let got = of_objects(&served.at.objects(request).await.unwrap());
    assert_eq!(got.objects, Vec::new());
    assert_eq!(got.missing, raw(&[root, history.absent]));

    let request = commits_request(&other, &[merge], &[history.commits[0]]);
    let got = of_commits(&served.at.commits(request).await.unwrap());
    assert_eq!(got.objects, Vec::new());
    assert_eq!(got.missing, raw(&[merge]));
    assert_eq!(got.unknown_haves, raw(&history.commits[..1]));
}

/// A connection whose streams take little before their reader does, so that a
/// reader that does not read is soon one the server waits for.
async fn narrow(served: &Served, token: &str) -> At {
    let (address, pin) = (served.server.api_addr(), served.server.pin());
    let url = RemoteUrl::parse(&format!("https://{address}")).unwrap();
    let channel = Endpoint::from_shared(format!("http://{address}"))
        .unwrap()
        .initial_stream_window_size(65_535)
        .initial_connection_window_size(65_535)
        .connect_with_connector(service_fn(move |_| {
            let (url, pin) = (url.clone(), pin.clone());
            async move {
                let stream = tls_connect(&url, Some(&pin)).await;
                stream
                    .map(TokioIo::new)
                    .map_err(|_| std::io::Error::other("no connection"))
            }
        }))
        .await
        .unwrap();
    At {
        channel,
        token: token.to_owned(),
        repo: served.at.repo.clone(),
    }
}

/// Eight MiB of blobs, which is many frames.
async fn many_frames(at: &At) -> Vec<ObjectId> {
    let blobs: Vec<Encoded> = (0..40_u8).map(|nth| blob(&vec![nth; 200 << 10])).collect();
    at.put(&blobs.iter().collect::<Vec<_>>()).await;
    blobs.iter().map(|(id, _)| *id).collect()
}

/// A stream of `ids`, not read yet.
async fn open(at: &At, ids: &[ObjectId]) -> Result<Streaming<v1::FetchObjectsResponse>, Status> {
    let request = objects_request(&at.repo, ids, EXACT, &[], &[]);
    let opened = at
        .client()
        .fetch_objects(client::request(request, &at.token))
        .await;
    opened.map(tonic::Response::into_inner)
}

/// As many streams of `ids` as one token may have.
async fn open_all(at: &At, ids: &[ObjectId]) -> Vec<Streaming<v1::FetchObjectsResponse>> {
    let mut streams = Vec::new();
    for _ in 0..16 {
        streams.push(open(at, ids).await.unwrap());
    }
    streams
}

/// How many frames came, and how the stream ended.
async fn to_the_end(stream: &mut Streaming<v1::FetchObjectsResponse>) -> (usize, Option<Status>) {
    let mut frames = 0;
    loop {
        match timeout(Duration::from_secs(30), stream.message())
            .await
            .expect("the stream ends")
        {
            Ok(Some(_)) => frames += 1,
            Ok(None) => return (frames, None),
            Err(status) => return (frames, Some(status)),
        }
    }
}

/// What a refusal or an ending says of itself.
fn metadata(status: &Status, key: &str) -> String {
    let detail = reef_api::error::detail(status).expect("a detail");
    detail.metadata.get(key).cloned().unwrap_or_default()
}

fn refused(status: &Status, limit: &str) {
    assert_eq!(status.code(), Code::ResourceExhausted, "{status:?}");
    assert_eq!(metadata(status, "limit"), limit);
}

/// A refusal that no wait clears, which a client does not retry.
fn beyond(status: &Status, limit: &str) {
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(metadata(status, "limit"), limit);
    let detail = reef_api::error::detail(status).unwrap();
    assert!(!detail.metadata.contains_key("retry_after_ms"));
}

/// A stream holds its place while its body lives, not until its headers are
/// answered: 16 a token and 64 a repository.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_and_a_repository_have_only_so_many_streams() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let ids = many_frames(&served.at).await;
    let mut held = Vec::new();
    let mut connections = Vec::new();
    for token in &served.readers {
        let at = narrow(&served, token).await;
        held.push(open_all(&at, &ids).await);
        refused(
            &open(&at, &ids).await.unwrap_err(),
            "fetch_streams_per_token",
        );
        connections.push(at);
    }
    let fifth = narrow(&served, &served.at.token).await;
    refused(
        &open(&fifth, &ids).await.unwrap_err(),
        "fetch_streams_per_repository",
    );
    let other = client::create(&served.at.channel, &served.admin, "other")
        .await
        .unwrap()
        .repository
        .unwrap()
        .id;
    let elsewhere = At {
        channel: fifth.channel.clone(),
        token: fifth.token.clone(),
        repo: other,
    };
    let got = of_objects(
        &elsewhere
            .objects(objects_request(&elsewhere.repo, &ids[..1], EXACT, &[], &[]))
            .await
            .unwrap(),
    );
    assert_eq!(got.missing, raw(&ids[..1]));

    // A reader that hangs up gives its place back.
    held[0].pop();
    until("a place is free", async || open(&fifth, &ids).await.is_ok()).await;
    let metrics = served.metrics().await;
    assert!(
        metrics.contains("limit=\"fetch_streams_per_token\"} 4\n"),
        "{metrics}"
    );
}

/// A reader that takes nothing is ended, and what it held is free again,
/// though nothing can be said to it.
#[tokio::test(flavor = "multi_thread")]
async fn a_reader_that_takes_no_frame_loses_its_places() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let timings = Timings {
        stream_stall: Duration::from_secs(1),
        stream_grace: Duration::from_secs(1),
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    let ids = many_frames(&served.at).await;
    let token = &served.readers[0];
    let stuck = narrow(&served, token).await;
    let mut streams = open_all(&stuck, &ids).await;
    let next = narrow(&served, token).await;
    refused(
        &open(&next, &ids).await.unwrap_err(),
        "fetch_streams_per_token",
    );

    until("the places are free", async || {
        open(&next, &ids).await.is_ok()
    })
    .await;
    let (_, ended) = to_the_end(&mut streams[0]).await;
    assert!(
        ended.is_some(),
        "a stalled stream ended as if it were whole"
    );
    let metrics = served.metrics().await;
    assert!(
        metrics.contains("reef_store_stream_stalls_total 16\n")
            && metrics.contains("reef_store_stream_connections_closed_total 1\n"),
        "{metrics}"
    );
}

/// A reader that comes back before its connection is closed is told why.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_reader_s_stream_ends_unavailable() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let timings = Timings {
        stream_stall: Duration::from_secs(1),
        stream_grace: Duration::from_secs(30),
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    let ids = many_frames(&served.at).await;
    let slow = narrow(&served, &served.at.token).await;
    let mut stream = open(&slow, &ids).await.unwrap();
    sleep(Duration::from_secs(3)).await;
    let (frames, ended) = to_the_end(&mut stream).await;
    let status = ended.expect("an ending");
    assert_eq!(status.code(), Code::Unavailable, "{status:?}");
    assert_eq!(metadata(&status, "cause"), "reader_stalled");
    assert!(frames < 8, "{frames} frames");
}

/// The 30 s of a call are for its first answer: a stream that is read goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_s_deadline_does_not_end_a_stream_that_is_read() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let timings = Timings {
        deadline: Duration::from_secs(2),
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    let ids = many_frames(&served.at).await;
    let slow = narrow(&served, &served.at.token).await;
    let mut stream = open(&slow, &ids).await.unwrap();
    let mut frames = Vec::new();
    while let Some(frame) = stream.message().await.unwrap() {
        frames.push(frame);
        sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(of_objects(&frames).objects.len(), ids.len());
    assert!(frames.len() >= 8, "{} frames", frames.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_ends_when_its_token_is_revoked() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let timings = Timings {
        stream_grace: Duration::from_secs(30),
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    let ids = many_frames(&served.at).await;
    let token = &served.readers[0];
    let slow = narrow(&served, token).await;
    let mut stream = open(&slow, &ids).await.unwrap();
    let id = token.split('_').nth(1).unwrap();
    assert!(
        reef_store::revoke_token(&served.store.config, None, &SystemClock, id)
            .await
            .unwrap()
    );
    until("the server refuses the token", async || {
        client::get(&served.at.channel, token, &served.at.repo)
            .await
            .is_err()
    })
    .await;
    sleep(Duration::from_secs(2)).await;
    let (frames, ended) = to_the_end(&mut stream).await;
    let status = ended.expect("an ending");
    assert_eq!(status.code(), Code::PermissionDenied, "{status:?}");
    assert_eq!(metadata(&status, "state"), "revoked");
    assert!(frames < 8, "{frames} frames");
}

/// What the replica read of the tokens too long ago lets no stream go on.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_ends_when_the_tokens_are_too_old() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let timings = Timings {
        token_poll: Duration::from_hours(1),
        stream_grace: Duration::from_secs(30),
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    let ids = many_frames(&served.at).await;
    let slow = narrow(&served, &served.at.token).await;
    let mut stream = open(&slow, &ids).await.unwrap();
    served.clock.advance(Duration::from_secs(19));
    sleep(Duration::from_secs(2)).await;
    let (frames, ended) = to_the_end(&mut stream).await;
    let status = ended.expect("an ending");
    assert_eq!(status.code(), Code::Unavailable, "{status:?}");
    assert_eq!(metadata(&status, "cause"), "tokens_unread");
    assert!(frames < 8, "{frames} frames");
}

/// Neither a reader that does not read nor a bucket that does not answer holds
/// one of the pool's connections.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_waits_holds_no_database_connection() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let ids = many_frames(&served.at).await;
    let in_use = "reef_store_db_pool_connections{state=\"in_use\"} 0\n";
    let slow = narrow(&served, &served.at.token).await;
    // Twice the pool.
    let _streams = open_all(&slow, &ids).await;
    until("no connection is held", async || {
        served.metrics().await.contains(in_use)
    })
    .await;

    let another = narrow(&served, &served.readers[0]).await;
    for _ in 0..8 {
        served
            .faults
            .fail(KeyMatch::Segments, FailPoint::Stall(Duration::from_secs(5)));
    }
    let _waiting = open_all(&another, &ids).await;
    sleep(Duration::from_secs(1)).await;
    let metrics = served.metrics().await;
    assert!(metrics.contains(in_use), "{metrics}");
    timeout(
        Duration::from_secs(2),
        client::get(&served.at.channel, &served.at.token, &served.at.repo),
    )
    .await
    .expect("another call is answered")
    .unwrap();
}

/// A tree of `count` files, each a blob of its own, and the blobs when they
/// are to be stored.
fn wide(count: u32, marker: u8) -> (Encoded, Vec<Encoded>) {
    let blobs: Vec<Encoded> = (0..count)
        .map(|at| blob(&[&at.to_le_bytes()[..], &[marker]].concat()))
        .collect();
    let names: Vec<String> = (0..count).map(|at| format!("f{at:06}")).collect();
    let entries: Vec<(&str, EntryValue<'_>)> = names
        .iter()
        .zip(&blobs)
        .map(|(name, blob)| (name.as_str(), file(blob)))
        .collect();
    (tree(&entries), blobs)
}

async fn put_many(at: &At, objects: &[Encoded]) {
    for some in objects.chunks(4096) {
        let bytes = some.iter().map(|(_, bytes)| bytes.clone()).collect();
        client::put(&at.channel, &at.token, &at.repo, bytes, Vec::new())
            .await
            .unwrap();
    }
}

/// The streams' budget: what each is counted as holding, its plan beside it,
/// and half of it for one token.
#[tokio::test(flavor = "multi_thread")]
async fn streams_hold_only_so_much_between_them() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let timings = Timings {
        stream_memory: 9 << 20,
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    let (root, blobs) = wide(20_000, 1);
    put_many(&served.at, &blobs).await;
    served.at.put(&[&root]).await;
    let small: Vec<ObjectId> = blobs[..10].iter().map(|(id, _)| *id).collect();
    // Streams too large to be sent to a reader that takes nothing.
    let ids = many_frames(&served.at).await;

    // A stream is counted as 4 MiB, and one token has 4.5 MiB.
    let one = narrow(&served, &served.readers[0]).await;
    let first = open(&one, &ids).await.unwrap();
    refused(&open(&one, &ids).await.unwrap_err(), "fetch_memory");
    let two = narrow(&served, &served.readers[1]).await;
    let second = open(&two, &ids).await.unwrap();
    let three = narrow(&served, &served.readers[2]).await;
    refused(&open(&three, &ids).await.unwrap_err(), "fetch_memory");
    drop((first, second));
    let few = objects_request(&served.at.repo, &small, EXACT, &[], &[]);
    until("the budget is free", async || {
        served.at.objects(few.clone()).await.is_ok()
    })
    .await;

    // Its plan is counted too: 20,000 ids are more than the half MiB left.
    let request = objects_request(&served.at.repo, &[root.0], FILES, &[], &[]);
    let status = served.at.objects(request).await.unwrap_err();
    beyond(&status, "fetch_memory");
    // A refused stream gives back what it held.
    until("the budget is free again", async || {
        served.at.objects(few.clone()).await.is_ok()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_walk_looks_at_only_so_many_entries() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    // Two rounds, each costing 16,384, the tree's 20 entries, 3 for the
    // bytes of the tree and 1 for looking ahead.
    for (work, passes) in [(32_791, false), (32_792, true)] {
        let timings = Timings {
            stream_walk_work: work,
            ..Timings::default()
        };
        let served = Served::timed(&services, timings).await;
        let (root, blobs) = wide(20, 1);
        put_many(&served.at, &blobs).await;
        served.at.put(&[&root]).await;
        let request = objects_request(&served.at.repo, &[root.0], FILES, &[], &[]);
        let got = served.at.objects(request).await;
        if passes {
            assert_eq!(of_objects(&got.unwrap()).objects.len(), 21);
        } else {
            beyond(&got.unwrap_err(), "fetch_walk");
        }
    }
}

/// More missing ids than one frame lists go on the frames that follow, and
/// each frame stays one a client decodes.
#[tokio::test(flavor = "multi_thread")]
async fn missing_ids_are_listed_over_as_many_frames_as_they_need() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let (root, blobs) = wide(20_000, 1);
    served.at.put(&[&root]).await;
    let request = objects_request(&served.at.repo, &[root.0], FILES, &[], &[]);
    let frames = served.at.objects(request).await.unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].missing_ids.len(), 16_384);
    let got = of_objects(&frames);
    assert_eq!(got.objects, vec![(root.1.clone(), false)]);
    let missing: Vec<ObjectId> = blobs.iter().map(|(id, _)| *id).collect();
    assert_eq!(got.missing, raw(&missing));
}

/// A resume token names a count of items sent: all of them leaves an empty
/// last frame, and more than there are is refused, as `MemoryStore` refuses.
#[tokio::test(flavor = "multi_thread")]
async fn a_resume_past_the_plan_is_refused_by_both_stores() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let (memory_store, in_memory) = memory().await;
    let stored = blob(b"stored");
    for at in [&served.at, &in_memory] {
        at.put(&[&stored]).await;
        // A token as the store would give it for a plan that names the
        // object `count` times.
        let resume = |count| {
            let mut request = objects_request(&at.repo, &[stored.0], EXACT, &[], &[]);
            let valid = validate_fetch_objects(&request).unwrap();
            let plan = vec![stored.0; count];
            let (mut tokens, _) = ResumeTokens::open(valid.fingerprint, &plan, None).unwrap();
            request.resume_token = tokens.at(count);
            request
        };
        let frames = at.objects(resume(1)).await.unwrap();
        assert_eq!(frames.len(), 1);
        assert!(frames[0].done && frames[0].objects.is_empty());
        let status = at.objects(resume(2)).await.unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
        let detail = reef_api::error::detail(&status).unwrap();
        assert_eq!(detail.reason, reef_api::error::INVALID_RESUME_TOKEN);
    }
    memory_store.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_blocked_repository_is_not_fetched_from() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    served
        .store
        .sql()
        .await
        .batch_execute(
            "UPDATE repositories
             SET blocked_at = now(), blocked_kind = 1, blocked_epoch = 1, blocked_sequence = 1",
        )
        .await
        .unwrap();
    let request = objects_request(&served.at.repo, &[], EXACT, &[], &[]);
    let status = served.at.objects(request).await.unwrap_err();
    assert_eq!(metadata(&status, "cause"), "repository_blocked");
    let request = commits_request(&served.at.repo, &[], &[]);
    let status = served.at.commits(request).await.unwrap_err();
    assert_eq!(metadata(&status, "cause"), "repository_blocked");
}

/// A tree, a large object and a commit the bucket altered are each listed
/// missing, and what lies beside them is sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_corrupt_tree_commit_or_large_object_does_not_end_the_stream() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let history = history();
    history.put(&served.at).await;
    let [first, second, side, merge] = history.commits[..] else {
        unreachable!("four commits");
    };
    let root = history.roots[0];
    let all = commits_request(&served.at.repo, &[merge], &[]);
    let whole = of_commits(&served.at.commits(all.clone()).await.unwrap());
    assert_eq!(whole.objects.len(), 4);

    served.corrupt(second).await;
    let got = of_commits(&served.at.commits(all).await.unwrap());
    assert_eq!(got.objects.len(), 3);
    assert_eq!(got.missing, raw(&[second]));

    served.corrupt(history.large.0).await;
    let request = objects_request(&served.at.repo, &[history.large.0, root], EXACT, &[], &[]);
    let got = of_objects(&served.at.objects(request).await.unwrap());
    assert_eq!(got.objects.len(), 1);
    assert_eq!(got.missing, raw(&[history.large.0]));

    // A tree the walk cannot read: nothing below it is named.
    served.corrupt(root).await;
    let request = objects_request(&served.at.repo, &[root, side, first], FILES, &[], &[]);
    let got = of_objects(&served.at.objects(request).await.unwrap());
    assert_eq!(got.objects, Vec::new());
    assert_eq!(got.missing, raw(&[root, side, first]));
}

/// A repository made since the last `ANALYZE` is one the planner expects a row
/// of. The planning's lookups still look each id up.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_the_statistics_do_not_know_is_fetched_by_its_ids() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let mut parent = ObjectId::ROOT_COMMIT;
    let commits: Vec<Encoded> = (0..2_000)
        .map(|at| {
            let next = commit(&[parent], ObjectId::EMPTY_TREE, &at.to_string());
            parent = next.0;
            next
        })
        .collect();
    put_many(&served.at, &commits).await;
    let sql = served.store.sql().await;
    let repo = &served.at.repo;
    sql.batch_execute(&format!(
        "ALTER TABLE objects SET (autovacuum_enabled = false);
         INSERT INTO segments
             (repo_id, segment_id, state, bytes, live, live_bytes, created_at)
         VALUES (('x{repo}')::bit(64)::bigint, decode(md5('seeded'), 'hex'), 1, 1, 1, 1, now());
         INSERT INTO objects
             (repo_id, object_id, kind, size, segment_id, segment_offset, complete,
              retained_until, created_at)
         SELECT ('x{repo}')::bit(64)::bigint, sha256(convert_to(g::text, 'UTF8')), 1, 10,
                decode(md5('seeded'), 'hex'), 0, true, now() + interval '30 days', now()
         FROM generate_series(1, 100000) AS g"
    ))
    .await
    .unwrap();
    let read = async || {
        // A backend reports what it read once it has been idle a second.
        sleep(Duration::from_secs(2)).await;
        sql.query_one(
            "SELECT (SELECT COALESCE(sum(idx_tup_read), 0)::bigint FROM pg_stat_user_indexes
                     WHERE relname = 'objects'),
                    (SELECT seq_tup_read FROM pg_stat_user_tables WHERE relname = 'objects')",
            &[],
        )
        .await
        .map(|row| row.get::<_, i64>(0) + row.get::<_, i64>(1))
        .unwrap()
    };
    let before = read().await;
    let tip = commits.last().unwrap().0;
    let request = commits_request(&served.at.repo, &[tip], &[commits[999].0]);
    let got = of_commits(&served.at.commits(request).await.unwrap());
    assert_eq!(got.objects.len(), 1_000);
    let ids: Vec<ObjectId> = commits[..1_000].iter().map(|(id, _)| *id).collect();
    let request = objects_request(&served.at.repo, &ids, EXACT, &[], &[]);
    let got = of_objects(&served.at.objects(request).await.unwrap());
    assert_eq!(got.objects.len(), 1_000);
    // The 2,000 commits of the plan, the 2,000 rows of the sending and the
    // 2,000 of the other fetch, each looked up a few times at most.
    let tuples = read().await - before;
    assert!(tuples < 40_000, "{tuples} tuples read");
}

/// A request's prefixes are held for its walk, and counted.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_s_prefixes_are_counted() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let timings = Timings {
        stream_memory: 9 << 20,
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    let mut request = objects_request(&served.at.repo, &[], FILES, &[], &[]);
    request.path_prefixes = (0..30_000).map(|at| format!("d{at:06}")).collect();
    let status = served.at.objects(request.clone()).await.unwrap_err();
    beyond(&status, "fetch_memory");
    request.path_prefixes.truncate(100);
    let got = of_objects(&served.at.objects(request).await.unwrap());
    assert_eq!(got.objects, Vec::new());
    assert_eq!(got.missing, Vec::<Vec<u8>>::new());
}

/// The authorizer is asked again while a stream lives, so a caller it no
/// longer allows is sent no more.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_ends_when_the_authorizer_no_longer_allows_it() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let allowed = Arc::new(Allowed(AtomicBool::new(true)));
    let authorizer = allowed.clone();
    let timings = Timings {
        stream_grace: Duration::from_secs(30),
        ..Timings::default()
    };
    let served = Served::with(&services, timings, move |seams| {
        seams.authorizer = authorizer;
    })
    .await;
    let ids = many_frames(&served.at).await;
    let slow = narrow(&served, &served.at.token).await;
    let mut stream = open(&slow, &ids).await.unwrap();
    allowed.0.store(false, Ordering::Relaxed);
    sleep(Duration::from_secs(2)).await;
    let (frames, ended) = to_the_end(&mut stream).await;
    let status = ended.expect("an ending");
    assert_eq!(status.code(), Code::PermissionDenied, "{status:?}");
    assert!(frames < 16, "{frames} frames");
}

/// A server that stops ends what is still streaming after `shutdown.grace`.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopping_server_ends_its_streams() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let ids = many_frames(&served.at).await;
    let slow = narrow(&served, &served.at.token).await;
    let mut stream = open(&slow, &ids).await.unwrap();
    let grace = served.store.config.shutdown.grace;
    let reader = tokio::spawn(async move {
        sleep(grace + Duration::from_millis(200)).await;
        to_the_end(&mut stream).await
    });
    timeout(grace + Duration::from_secs(5), served.server.shutdown())
        .await
        .expect("the server stops");
    let (_, ended) = reader.await.unwrap();
    assert!(ended.is_some(), "the stream ended as if it were whole");
}

/// One query follows every parent of the commits it finds, and looks no more
/// ids up than the rows it may answer, absent parents among them.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_looks_up_no_more_ids_than_it_may_answer() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    // A chain of 11 commits, each naming 1,023 parents that are not stored.
    // 10,000 ids take the walk through all but the last.
    let mut links = vec![commit(&[ObjectId::ROOT_COMMIT], ObjectId::EMPTY_TREE, "0")];
    for nth in 1..11_u32 {
        let mut parents: Vec<ObjectId> = (0..1_023_u32)
            .map(|at| ObjectId::of(&[nth.to_le_bytes(), at.to_le_bytes()].concat()))
            .collect();
        parents.push(links.last().unwrap().0);
        links.push(commit(&parents, ObjectId::EMPTY_TREE, &nth.to_string()));
    }
    served.at.put(&links.iter().collect::<Vec<_>>()).await;
    let asked = async |id, within| {
        let (config, repo) = (&served.store.config, &served.at.repo);
        reef_store::testing::ancestors(config, repo, &[id], within).await
    };
    let tip = links.last().unwrap().0;
    let found = asked(tip, Duration::from_secs(6)).await.unwrap();
    assert_eq!(found.len(), 10);
    let found = asked(links[1].0, Duration::from_secs(6)).await.unwrap();
    assert_eq!(found.len(), 2);
    // Postgres ends a query that runs too long, not the replica alone.
    let ended = asked(tip, Duration::from_millis(1)).await.unwrap_err();
    // The client reads a bind or a fetch only until it has what it asked for:
    // an end that comes right after is told to the next request, as a
    // transaction that has failed.
    let by_postgres = ["statement timeout", "transaction is aborted"];
    assert!(
        by_postgres.iter().any(|told| ended.contains(told)),
        "{ended}"
    );
    // And the fetch has the whole chain.
    let request = commits_request(&served.at.repo, &[tip], &[]);
    let got = of_commits(&served.at.commits(request).await.unwrap());
    assert_eq!(got.objects.len(), 11);
}

/// The parents a commit plan looks up count against the walk, whether the
/// store holds them or not.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_s_absent_parents_count_toward_its_walk() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let timings = Timings {
        stream_walk_work: 100_000,
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    // 100,352 parents between them, none of them stored.
    let wide: Vec<Encoded> = (0..98_u32)
        .map(|nth| {
            let absent: Vec<ObjectId> = (0..1_024_u32)
                .map(|at| ObjectId::of(&[nth.to_le_bytes(), at.to_le_bytes()].concat()))
                .collect();
            commit(&absent, ObjectId::EMPTY_TREE, &nth.to_string())
        })
        .collect();
    served.at.put(&wide.iter().collect::<Vec<_>>()).await;
    let wants: Vec<ObjectId> = wide.iter().map(|(id, _)| *id).collect();
    let request = commits_request(&served.at.repo, &wants, &[]);
    let status = served.at.commits(request).await.unwrap_err();
    beyond(&status, "fetch_walk");
}

/// However many streams one token has planning, some of the places for reading
/// rows are left to others.
#[tokio::test(flavor = "multi_thread")]
async fn one_token_leaves_the_others_places_to_read() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let first = commit(&[ObjectId::ROOT_COMMIT], ObjectId::EMPTY_TREE, "one");
    served.at.put(&[&first]).await;
    let holder = served.store.sql().await;
    holder
        .batch_execute("BEGIN; LOCK TABLE objects IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let watcher = served.store.sql().await;
    let waiting = async || {
        let row = watcher
            .query_one(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
                &[],
            )
            .await
            .unwrap();
        row.get::<_, i64>(0)
    };
    let open = async |token: &str| {
        let request = commits_request(&served.at.repo, &[first.0], &[]);
        let request = client::request(request, token);
        served.at.client().fetch_commits(request).await.unwrap()
    };
    let mut streams = Vec::new();
    for _ in 0..8 {
        streams.push(open(&served.readers[0]).await);
    }
    // A pool of 8 leaves streams 4 places, and one token 2 of them.
    until("the token's reads wait", async || waiting().await >= 2).await;
    sleep(Duration::from_millis(300)).await;
    assert_eq!(waiting().await, 2);
    streams.push(open(&served.readers[1]).await);
    until("another token's read waits beside them", async || {
        waiting().await == 3
    })
    .await;
    holder.batch_execute("ROLLBACK").await.unwrap();
}

/// Large fetches cannot take the whole budget: a token that holds nothing
/// finds room for a small one.
#[tokio::test(flavor = "multi_thread")]
async fn a_small_fetch_gets_through_when_large_ones_fill_the_budget() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let timings = Timings {
        stream_memory: 18 << 20,
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    let ids = many_frames(&served.at).await;
    let mut held = Vec::new();
    let mut connections = Vec::new();
    for token in &served.readers[..2] {
        let at = narrow(&served, token).await;
        while let Ok(stream) = open(&at, &ids).await {
            held.push(stream);
        }
        connections.push(at);
    }
    let third = narrow(&served, &served.readers[2]).await;
    let request = objects_request(&third.repo, &ids[..1], EXACT, &[], &[]);
    let got = of_objects(&third.objects(request).await.expect("a small fetch"));
    assert_eq!(got.objects.len(), 1);
}

/// [`ScopeAuthorizer`], but for one token on any repository once it is named.
struct Denied(std::sync::Mutex<String>);

impl Authorizer for Denied {
    fn allow(
        &self,
        caller: &Caller,
        resource: Resource<'_>,
        access: Access,
        method: &str,
    ) -> Result<(), AuthError> {
        if *self.0.lock().unwrap() == caller.token_id && matches!(resource, Resource::Repository(_))
        {
            return Err(AuthError::Denied {
                method: method.to_owned(),
                access,
                scope: caller.scope,
            });
        }
        ScopeAuthorizer.allow(caller, resource, access, method)
    }
}

/// A connection that takes little of each stream before it is read, and much
/// of all of them together, so that one stream unread does not stop another.
async fn roomy(served: &Served, token: &str) -> At {
    let (address, pin) = (served.server.api_addr(), served.server.pin());
    let url = RemoteUrl::parse(&format!("https://{address}")).unwrap();
    let channel = Endpoint::from_shared(format!("http://{address}"))
        .unwrap()
        .initial_stream_window_size(65_535)
        .initial_connection_window_size(16 << 20)
        .connect_with_connector(service_fn(move |_| {
            let (url, pin) = (url.clone(), pin.clone());
            async move {
                let stream = tls_connect(&url, Some(&pin)).await;
                stream
                    .map(TokioIo::new)
                    .map_err(|_| std::io::Error::other("no connection"))
            }
        }))
        .await
        .unwrap();
    At {
        channel,
        token: token.to_owned(),
        repo: served.at.repo.clone(),
    }
}

/// An ending that is neither a stall nor a token's gives its reader as long as
/// a frame gets before it closes the connection, which others may be using.
#[tokio::test(flavor = "multi_thread")]
async fn an_ending_other_than_a_stall_leaves_the_connection_a_while() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let denied = Arc::new(Denied(std::sync::Mutex::default()));
    let authorizer = denied.clone();
    let timings = Timings {
        stream_grace: Duration::from_secs(1),
        ..Timings::default()
    };
    let served = Served::with(&services, timings, move |seams| {
        seams.authorizer = authorizer;
    })
    .await;
    let ids = many_frames(&served.at).await;
    let shared = roomy(&served, &served.readers[0]).await;
    let other = At {
        channel: shared.channel.clone(),
        token: served.readers[1].clone(),
        repo: shared.repo.clone(),
    };
    let _unread = open(&shared, &ids).await.unwrap();
    let mut read = open(&other, &ids).await.unwrap();
    let token_id = served.readers[0].split('_').nth(1).unwrap();
    token_id.clone_into(&mut denied.0.lock().unwrap());
    let mut frames = Vec::new();
    while let Some(frame) = read.message().await.expect("the other token's stream") {
        frames.push(frame);
        sleep(Duration::from_millis(300)).await;
    }
    assert_eq!(of_objects(&frames).objects.len(), ids.len());
}

/// A tree of directories, each holding one tree of one file nobody stored.
fn directories(count: u32) -> (Encoded, Vec<Encoded>) {
    let below: Vec<Encoded> = (0..count)
        .map(|at| {
            let file = blob(&at.to_le_bytes());
            let name = format!("f{at}");
            tree(&[(name.as_str(), self::file(&file))])
        })
        .collect();
    let names: Vec<String> = (0..count).map(|at| format!("d{at:06}")).collect();
    let entries: Vec<(&str, EntryValue<'_>)> = names
        .iter()
        .zip(&below)
        .map(|(name, (id, _))| (name.as_str(), EntryValue::Tree(*id)))
        .collect();
    (tree(&entries), below)
}

/// Each round of reads costs a walk, so a tree too deep to see past is
/// refused, and one as large that is broad is not.
#[tokio::test(flavor = "multi_thread")]
async fn each_round_of_reads_costs_a_walk() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let timings = Timings {
        stream_walk_work: 200_000,
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    let (broad, below) = directories(400);
    put_many(&served.at, &below).await;
    served.at.put(&[&broad]).await;
    let mut chain = vec![tree(&[])];
    for _ in 0..40 {
        let under = chain.last().unwrap().0;
        chain.push(tree(&[("d", EntryValue::Tree(under))]));
    }
    put_many(&served.at, &chain).await;

    let request = objects_request(&served.at.repo, &[broad.0], TREES, &[], &[]);
    let got = of_objects(&served.at.objects(request).await.unwrap());
    assert_eq!(got.objects.len(), 401);
    let top = chain.last().unwrap().0;
    let request = objects_request(&served.at.repo, &[top], TREES, &[], &[]);
    let status = served.at.objects(request).await.unwrap_err();
    beyond(&status, "fetch_walk");
}

/// The store's bucket, holding back the reads of keys that name one
/// repository until it is opened, and counting the bytes being read at once.
struct Gate {
    inner: Arc<dyn Bucket>,
    held: std::sync::Mutex<Option<String>>,
    open: tokio::sync::watch::Sender<bool>,
    /// The ranges and bytes of segments asked for since [`Gate::hold_one`].
    ranges: AtomicU64,
    asked: AtomicU64,
    /// Which of those ranges waits for [`Gate::open`], counting from 1.
    waits: AtomicU64,
}

impl Gate {
    fn over(inner: Arc<dyn Bucket>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            held: std::sync::Mutex::default(),
            open: tokio::sync::watch::Sender::new(false),
            ranges: AtomicU64::new(0),
            asked: AtomicU64::new(0),
            waits: AtomicU64::new(0),
        })
    }

    fn hold(&self, repository: &str) {
        *self.held.lock().unwrap() = Some(format!("r/{repository}/"));
    }

    /// Holds the `nth` range asked for from now, which keeps the round it
    /// belongs to from ending. The others are still asked for.
    fn hold_one(&self, nth: u64) {
        self.ranges.store(0, Ordering::Relaxed);
        self.asked.store(0, Ordering::Relaxed);
        self.waits.store(nth, Ordering::Relaxed);
    }

    fn open(&self) {
        self.open.send_replace(true);
    }
}

#[async_trait::async_trait]
impl Bucket for Gate {
    async fn put(
        &self,
        key: &Key,
        bytes: hyper::body::Bytes,
        condition: Condition,
    ) -> Result<Put, BucketError> {
        self.inner.put(key, bytes, condition).await
    }

    async fn get(
        &self,
        key: &Key,
        range: Option<std::ops::Range<u64>>,
    ) -> Result<Option<(hyper::body::Bytes, String)>, BucketError> {
        let Some(wanted) = range.clone() else {
            return self.inner.get(key, range).await;
        };
        let held = self.held.lock().unwrap().clone();
        self.asked
            .fetch_add(wanted.end - wanted.start, Ordering::Relaxed);
        let nth = self.ranges.fetch_add(1, Ordering::Relaxed) + 1;
        if held.is_some_and(|held| key.as_str().contains(&held))
            || nth == self.waits.load(Ordering::Relaxed)
        {
            let mut open = self.open.subscribe();
            let _ = open.wait_for(|open| *open).await;
        }
        self.inner.get(key, range).await
    }

    async fn head(&self, key: &Key) -> Result<Option<u64>, BucketError> {
        self.inner.head(key).await
    }

    async fn delete(&self, key: &Key) -> Result<(), BucketError> {
        self.inner.delete(key).await
    }

    async fn list(&self, request: &List<'_>) -> Result<ListPage, BucketError> {
        self.inner.list(request).await
    }
}

/// A served store behind a [`Gate`].
async fn gated(services: &TestServices, timings: Timings) -> (Served, Arc<Gate>) {
    let gate = Arc::new(std::sync::OnceLock::new());
    let made = gate.clone();
    let served = Served::with(services, timings, move |seams| {
        let inner = seams.bucket.take().expect("a bucket");
        let gate = made.get_or_init(|| Gate::over(inner));
        seams.bucket = Some(gate.clone());
    })
    .await;
    let gate = gate.get().expect("a gate").clone();
    (served, gate)
}

/// Of the haves' trees beside one tree, only the first that come to 32 MiB
/// together are read, in the request's order.
#[tokio::test(flavor = "multi_thread")]
async fn haves_left_out_beside_a_tree_are_not_read() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let (served, gate) = gated(&services, Timings::default()).await;
    // Three trees of 12 MiB, each with a file of its own under the first name.
    let pad = "p".repeat(996);
    let names: Vec<String> = (0..12_500).map(|at| format!("{at:05}{pad}")).collect();
    let files = [blob(b"1"), blob(b"2"), blob(b"3")];
    let haves = files.each_ref().map(|own| {
        let mut entries: Vec<(&str, EntryValue<'_>)> = names
            .iter()
            .map(|name| (name.as_str(), file(&files[0])))
            .collect();
        entries[0].1 = file(own);
        tree(&entries)
    });
    let root = tree(&[(names[0].as_str(), file(&files[2]))]);
    served.at.put(&files.each_ref()).await;
    served.at.put(&[&root]).await;
    for have in &haves {
        served.at.put_large(have).await;
    }
    let size = haves[0].1.len() as u64;
    let fetched = async |order: [usize; 3]| {
        let order = order.map(|nth| haves[nth].0);
        let request = objects_request(&served.at.repo, &[root.0], FILES, &[], &order);
        gate.hold_one(0);
        let frames = served.at.objects(request).await.unwrap();
        (
            of_objects(&frames).objects.len(),
            gate.asked.load(Ordering::Relaxed),
        )
    };
    // The third is left out, and its file is sent though the client has it.
    let (sent, asked) = fetched([0, 1, 2]).await;
    assert_eq!(sent, 2);
    assert!((2 * size..3 * size).contains(&asked), "{asked} of {size}");
    let (sent, _) = fetched([2, 0, 1]).await;
    assert_eq!(sent, 1, "the file is the first have's");
}

/// What a round decodes counts until the walk drops it: a fetch with no room
/// for that, and room for what is left of it, is answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_is_not_refused_for_what_its_walk_drops() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    // Half a MiB for a stream beside what every one is counted as.
    let timings = Timings {
        stream_memory: 9 << 20,
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    let dirs: Vec<Encoded> = (0..100)
        .map(|at| {
            let names: Vec<String> = (0..200).map(|file| format!("{at:03}-{file:03}")).collect();
            let empty = blob(b"");
            let entries: Vec<(&str, EntryValue<'_>)> = names
                .iter()
                .map(|name| (name.as_str(), file(&empty)))
                .collect();
            tree(&entries)
        })
        .collect();
    let names: Vec<String> = (0..dirs.len()).map(|at| format!("d{at:03}")).collect();
    let entries: Vec<(&str, EntryValue<'_>)> = names
        .iter()
        .zip(&dirs)
        .map(|(name, dir)| (name.as_str(), EntryValue::Tree(dir.0)))
        .collect();
    let root = tree(&entries);
    put_many(&served.at, &dirs).await;
    served.at.put(&[&root]).await;
    let request = objects_request(&served.at.repo, &[root.0], TREES, &[], &[]);
    let frames = served.at.objects(request).await.unwrap();
    assert_eq!(of_objects(&frames).objects.len(), 101);
    let metrics = served.metrics().await;
    let none = r#"{limit="fetch_memory"} 0"#;
    assert!(metrics.contains(none), "{metrics}");
}

/// A plan with no room for what its walk reads looks ahead in the turn it
/// walked in, which drops the haves' trees before the count: one new commit
/// beside 16 in a directory of 30,000 files.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_with_no_room_is_counted_once_its_haves_are_dropped() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    // 20 MiB for a stream beside what every one is counted as: the walk holds
    // 23 MiB before it looks ahead, and 1.4 MiB after.
    let timings = Timings {
        stream_memory: 48 << 20,
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    let base = blob(b"base");
    let changed: Vec<Encoded> = (0..17).map(|commit: u8| blob(&[commit])).collect();
    served.at.put(&[&base]).await;
    put_many(&served.at, &changed).await;
    // Each commit changes one file more.
    let names: Vec<String> = (0..30_000).map(|at| format!("f{at:06}")).collect();
    let mut entries: Vec<(&str, EntryValue<'_>)> = names
        .iter()
        .map(|name| (name.as_str(), file(&base)))
        .collect();
    let mut roots = Vec::new();
    for (commit, own) in changed.iter().enumerate() {
        entries[commit].1 = file(own);
        let root = tree(&entries);
        served.at.put_large(&root).await;
        roots.push(root.0);
    }
    let newest_first: Vec<ObjectId> = roots[..16].iter().rev().copied().collect();
    let request = objects_request(&served.at.repo, &roots[16..], FILES, &[], &newest_first);
    let frames = served.at.objects(request).await.unwrap();
    assert_eq!(of_objects(&frames).objects.len(), 2);
}

/// A repository of its own with one tree of over 1 MiB, which makes the plan
/// of a fetch of it wide.
async fn wide_tree(served: &Served, name: &str) -> (At, ObjectId) {
    let repo = client::create(&served.at.channel, &served.admin, name)
        .await
        .unwrap()
        .repository
        .unwrap()
        .id;
    let at = At {
        channel: served.at.channel.clone(),
        token: served.at.token.clone(),
        repo,
    };
    let (root, _) = wide(30_000, 1);
    assert!(root.1.len() > PART);
    at.put_large(&root).await;
    (at, root.0)
}

/// A fetch of the trees under `root`, by `token`, as it runs.
fn fetching(
    at: &At,
    token: &str,
    root: ObjectId,
) -> tokio::task::JoinHandle<Result<Vec<v1::FetchObjectsResponse>, Status>> {
    let at = At {
        channel: at.channel.clone(),
        token: token.to_owned(),
        repo: at.repo.clone(),
    };
    tokio::spawn(async move {
        let request = objects_request(&at.repo, &[root], TREES, &[], &[]);
        at.objects(request).await
    })
}

/// One token's wide plans take one place between them, so another token's
/// goes ahead of the second.
#[tokio::test(flavor = "multi_thread")]
async fn one_token_takes_one_wide_place() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let (served, gate) = gated(&services, Timings::default()).await;
    let (slow, slow_root) = wide_tree(&served, "slow").await;
    let (other, other_root) = wide_tree(&served, "other").await;
    gate.hold(&slow.repo);
    let held = [0, 1].map(|_| fetching(&slow, &served.readers[0], slow_root));
    sleep(Duration::from_secs(1)).await;
    let got = timeout(
        Duration::from_secs(10),
        fetching(&other, &served.readers[1], other_root),
    )
    .await
    .expect("another token's plan")
    .unwrap();
    assert_eq!(of_objects(&got.unwrap()).objects.len(), 1);
    gate.open();
    for fetch in held {
        assert_eq!(of_objects(&fetch.await.unwrap().unwrap()).objects.len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_third_wide_plan_waits_and_then_runs() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let (served, gate) = gated(&services, Timings::default()).await;
    let (slow, slow_root) = wide_tree(&served, "slow").await;
    let (other, other_root) = wide_tree(&served, "other").await;
    gate.hold(&slow.repo);
    let held = [0, 1].map(|nth| fetching(&slow, &served.readers[nth], slow_root));
    sleep(Duration::from_secs(1)).await;
    let third = fetching(&other, &served.readers[2], other_root);
    sleep(Duration::from_secs(2)).await;
    assert!(!third.is_finished(), "a third wide plan beside two");
    gate.open();
    assert_eq!(of_objects(&third.await.unwrap().unwrap()).objects.len(), 1);
    for fetch in held {
        fetch.await.unwrap().unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wide_plan_waits_only_so_long() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let timings = Timings {
        stream_wide_wait: Duration::from_secs(1),
        ..Timings::default()
    };
    let (served, gate) = gated(&services, timings).await;
    let (slow, slow_root) = wide_tree(&served, "slow").await;
    let (other, other_root) = wide_tree(&served, "other").await;
    gate.hold(&slow.repo);
    let held = [0, 1].map(|nth| fetching(&slow, &served.readers[nth], slow_root));
    sleep(Duration::from_secs(1)).await;
    let third = fetching(&other, &served.readers[2], other_root);
    let status = timeout(Duration::from_secs(10), third)
        .await
        .expect("an answer")
        .unwrap()
        .unwrap_err();
    refused(&status, "fetch_wide");
    gate.open();
    for fetch in held {
        fetch.await.unwrap().unwrap();
    }
}

/// Small trees uploaded among files share their segments with them, and a
/// round that reads the trees reads what lies between.
#[tokio::test(flavor = "multi_thread")]
async fn a_round_of_planning_reads_only_so_much_of_the_segments() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let (served, gate) = gated(&services, Timings::default()).await;
    let mut trees = Vec::new();
    for segment in 0..9_u32 {
        let files: Vec<Encoded> = (0..150_u32)
            .map(|at| blob(&(segment * 150 + at).to_le_bytes().repeat(3 << 10)))
            .collect();
        let small: Vec<Encoded> = (0..100_u32)
            .map(|at| {
                let absent = blob(&[segment.to_le_bytes(), at.to_le_bytes()].concat());
                tree(&[("f", file(&absent))])
            })
            .collect();
        let bytes = files.iter().chain(&small).map(|(_, b)| b.clone()).collect();
        client::put(
            &served.at.channel,
            &served.at.token,
            &served.at.repo,
            bytes,
            Vec::new(),
        )
        .await
        .unwrap();
        trees.extend(small);
    }
    let names: Vec<String> = (0..trees.len()).map(|at| format!("d{at:03}")).collect();
    let entries: Vec<(&str, EntryValue<'_>)> = names
        .iter()
        .zip(&trees)
        .map(|(name, (id, _))| (name.as_str(), EntryValue::Tree(*id)))
        .collect();
    let root = tree(&entries);
    served.at.put(&[&root]).await;
    // The first range is the root's. The second is of the round after it,
    // which would read every tree if nothing bounded it.
    gate.hold_one(2);
    let fetch = fetching(&served.at, &served.at.token, root.0);
    let mut asked = 0;
    loop {
        sleep(Duration::from_secs(1)).await;
        let now = gate.asked.load(Ordering::Relaxed);
        if now == asked && gate.ranges.load(Ordering::Relaxed) > 1 {
            break;
        }
        asked = now;
    }
    assert!(asked <= 10 << 20, "{asked} bytes for one round");
    gate.open();
    let got = of_objects(&fetch.await.unwrap().unwrap());
    assert_eq!(got.objects.len(), 1 + trees.len());
}

/// What lies between two wanted objects 64 KiB or more apart is not read, and
/// is not counted: trees among large files are still read in one round.
#[tokio::test(flavor = "multi_thread")]
async fn a_round_counts_what_it_reads_not_what_lies_between() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    // Three rounds' worth: the root's, one for the trees, and one to spare.
    let timings = Timings {
        stream_walk_work: 3 * (1 << 14) + 1_000,
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    let mut trees = Vec::new();
    for segment in 0..12_u32 {
        let files: Vec<Encoded> = (0..12_u32)
            .map(|at| blob(&(segment * 12 + at).to_le_bytes().repeat(50 << 10)))
            .collect();
        let small: Vec<Encoded> = (0..8_u32)
            .map(|at| {
                let absent = blob(&[segment.to_le_bytes(), at.to_le_bytes()].concat());
                tree(&[("f", file(&absent))])
            })
            .collect();
        let bytes = files.iter().chain(&small).map(|(_, b)| b.clone()).collect();
        client::put(
            &served.at.channel,
            &served.at.token,
            &served.at.repo,
            bytes,
            Vec::new(),
        )
        .await
        .unwrap();
        trees.extend(small);
    }
    let names: Vec<String> = (0..trees.len()).map(|at| format!("d{at:03}")).collect();
    let entries: Vec<(&str, EntryValue<'_>)> = names
        .iter()
        .zip(&trees)
        .map(|(name, (id, _))| (name.as_str(), EntryValue::Tree(*id)))
        .collect();
    let root = tree(&entries);
    served.at.put(&[&root]).await;
    let request = objects_request(&served.at.repo, &[root.0], TREES, &[], &[]);
    let got = of_objects(&served.at.objects(request).await.unwrap());
    assert_eq!(got.objects.len(), 1 + trees.len());
}

/// A plan walks its trees in one of the replica's places, and gives it back.
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_walks_in_a_place_and_gives_it_back() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let timings = Timings {
        stream_walk_places: 1,
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    let (root, blobs) = wide(20, 1);
    put_many(&served.at, &blobs).await;
    served.at.put(&[&root]).await;

    let places = served.server.walk_places();
    let request = objects_request(&served.at.repo, &[root.0], FILES, &[], &[]);
    let frames = served.at.objects(request.clone()).await.unwrap();
    assert_eq!(of_objects(&frames).objects.len(), 21);
    assert_eq!(places.available_permits(), 1);
    // A plan that asks for a place is refused once there are none to be had.
    places.close();
    let status = served.at.objects(request).await.unwrap_err();
    assert_eq!(status.code(), Code::Unavailable, "planned without a place");
}

/// A large object is counted twice while it is read: the bytes, and the copy
/// that is hashed.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_object_is_counted_twice_while_it_is_read() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    // One token has 12 MiB: room for a stream and 5 MiB once, and not twice.
    let timings = Timings {
        stream_memory: 24 << 20,
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    let (large, _) = wide(125_000, 1);
    assert!(
        (5 << 20..6 << 20).contains(&large.1.len()),
        "{}",
        large.1.len()
    );
    served.at.put_large(&large).await;
    let request = objects_request(&served.at.repo, &[large.0], EXACT, &[], &[]);
    let status = served.at.objects(request).await.unwrap_err();
    assert_eq!(metadata(&status, "limit"), "fetch_memory", "{status:?}");
}

/// `length` commits in a line from `parent`.
fn line(mut parent: ObjectId, length: usize, name: &str) -> Vec<Encoded> {
    (0..length)
        .map(|at| {
            let next = commit(&[parent], ObjectId::EMPTY_TREE, &format!("{name} {at}"));
            parent = next.0;
            next
        })
        .collect()
}

/// What `FetchCommits` sends, by id, in the order sent.
async fn fetched(at: &At, wants: &[ObjectId], haves: &[ObjectId]) -> Vec<ObjectId> {
    let request = commits_request(&at.repo, wants, haves);
    let got = of_commits(&at.commits(request).await.unwrap());
    got.objects
        .iter()
        .map(|(bytes, _)| ObjectId::of(bytes))
        .collect()
}

/// Each commit row's generation, by id.
async fn generations(served: &Served, commits: &[Encoded]) -> Vec<Option<i64>> {
    let sql = served.store.sql().await;
    let mut found = Vec::new();
    for (id, _) in commits {
        let row = sql
            .query_one(
                "SELECT generation FROM objects WHERE object_id = $1",
                &[&id.as_bytes().as_slice()],
            )
            .await
            .unwrap();
        found.push(row.get(0));
    }
    found
}

async fn check(at: &At, ids: &[ObjectId]) {
    let request = v1::CheckObjectsRequest {
        repository: at.repo.clone(),
        ids: raw(ids),
    };
    let request = client::request(request, &at.token);
    at.client().check_objects(request).await.unwrap();
}

/// A commit's generation is the longest path to it from the root, and is
/// stored once its closure is: as it is put, as a part completes it, or as a
/// walk finds it whole. A fetch is in the same order with or without.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_has_its_generation_once_it_is_complete() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let served = Served::start(&services).await;
    let at = &served.at;

    // Parents first: a line of 3, a branch of 1 and a merge too large to be
    // put whole.
    let trunk = line(ObjectId::ROOT_COMMIT, 3, "trunk");
    let side = line(trunk[0].0, 1, "side");
    let merge = commit(
        &[side[0].0, trunk[2].0],
        ObjectId::EMPTY_TREE,
        &"m".repeat(PART + 10),
    );
    at.put(&trunk.iter().chain(&side).collect::<Vec<_>>()).await;
    at.put_large(&merge).await;
    assert_eq!(
        generations(&served, &trunk).await,
        [Some(1), Some(2), Some(3)]
    );
    assert_eq!(generations(&served, &side).await, [Some(2)]);
    assert_eq!(
        generations(&served, std::slice::from_ref(&merge)).await,
        [Some(4)]
    );

    // Children first: none is whole, until all of them are asked about.
    let late = line(merge.0, 2_000, "late");
    let backwards: Vec<Encoded> = late.iter().rev().cloned().collect();
    for some in backwards.chunks(700) {
        put_many(at, some).await;
    }
    // The oldest 600 were put last, on a parent that was there.
    let stored = generations(&served, &late[599..=600]).await;
    assert_eq!(stored, [Some(604), None]);
    let tip = late[1_999].0;
    let before = fetched(at, &[tip], &[side[0].0]).await;
    let part = fetched(at, &[tip], &[late[1_000].0]).await;

    check(at, &late.iter().map(|(id, _)| *id).collect::<Vec<_>>()).await;
    let expected: Vec<Option<i64>> = (5..2_005).map(Some).collect();
    assert_eq!(generations(&served, &late).await, expected);

    let mut sent: Vec<ObjectId> = vec![trunk[1].0, trunk[2].0, merge.0];
    sent.extend(late.iter().map(|(id, _)| *id));
    assert_eq!(before, sent);
    assert_eq!(fetched(at, &[tip], &[side[0].0]).await, sent);
    assert_eq!(part, sent[3 + 1_001..]);
    assert_eq!(fetched(at, &[tip], &[late[1_000].0]).await, part);
}

/// The tuples of `objects` that Postgres has read, through its indexes or not.
async fn tuples_read(sql: &tokio_postgres::Client) -> i64 {
    // A backend reports what it read once it has been idle a second.
    sleep(Duration::from_secs(2)).await;
    sql.query_one(
        "SELECT (SELECT COALESCE(sum(idx_tup_read), 0)::bigint FROM pg_stat_user_indexes
                 WHERE relname = 'objects'),
                (SELECT seq_tup_read FROM pg_stat_user_tables WHERE relname = 'objects')",
        &[],
    )
    .await
    .map(|row| row.get::<_, i64>(0) + row.get::<_, i64>(1))
    .unwrap()
}

/// One new commit on a history of 200,000 reads a few rows of it. And a
/// stream that may hold 6 MiB of plan, which that history does not fit: a
/// client with haves still fetches from it, one that is up to date and one
/// that asks for an old branch.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_history_is_fetched_from_with_haves() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let timings = Timings {
        stream_memory: 20 << 20,
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    let at = &served.at;
    let trunk = line(ObjectId::ROOT_COMMIT, 200_000, "long");
    let old = line(trunk[4].0, 3, "old branch");
    put_many(at, &trunk).await;
    put_many(at, &old).await;
    let tip = trunk[199_999].0;
    let sql = served.store.sql().await;

    let before = tuples_read(&sql).await;
    assert_eq!(fetched(at, &[tip], &[trunk[199_998].0]).await, [tip]);
    let tuples = tuples_read(&sql).await - before;
    assert!(tuples < 500, "{tuples} tuples read");

    let clone = commits_request(&at.repo, &[tip], &[]);
    beyond(&at.commits(clone).await.unwrap_err(), "fetch_memory");
    let branch: Vec<ObjectId> = old.iter().map(|(id, _)| *id).collect();
    assert_eq!(fetched(at, &[old[2].0], &[tip]).await, branch);
}

/// A history in which every merge brings a branch that left the trunk long
/// before. The walk down to the haves comes to such branches one commit at a
/// time, and each must not cost a query: the walk bound here is enough for
/// about a hundred.
#[tokio::test(flavor = "multi_thread")]
async fn merges_of_old_branches_are_fetched_in_few_queries() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let timings = Timings {
        stream_walk_work: 2 << 20,
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    let at = &served.at;
    let mut state = 821_u64;
    let mut below = move |bound: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        usize::try_from((state >> 33) % bound as u64).unwrap()
    };
    let mut all = line(ObjectId::ROOT_COMMIT, 1, "merged");
    // The trunk's commits, and how many commits each one leaves behind it.
    let mut trunk = vec![(all[0].0, 1)];
    for merge in 0..7_000 {
        let from = trunk.len() - 1 - below(trunk.len().min(2_000));
        let branch = line(trunk[from].0, 1 + below(12), &format!("branch {merge}"));
        let parents = [trunk[trunk.len() - 1].0, branch[branch.len() - 1].0];
        all.extend(branch);
        all.push(commit(
            &parents,
            ObjectId::EMPTY_TREE,
            &format!("merge {merge}"),
        ));
        trunk.push((all[all.len() - 1].0, all.len()));
    }
    put_many(at, &all).await;

    let tip = trunk[7_000].0;
    let clone: &[(ObjectId, usize)] = &[];
    for haves in [
        clone,
        &trunk[6_999..7_000],
        &trunk[6_900..6_901],
        &trunk[6_000..6_001],
    ] {
        // Each branch is merged by the merge made for it, so what a have on
        // the trunk lacks is what was made after it.
        let (ids, had): (Vec<ObjectId>, Vec<usize>) = haves.iter().copied().unzip();
        let mut sent = fetched(at, &[tip], &ids).await;
        let mut lacked: Vec<ObjectId> = all[had.first().copied().unwrap_or(0)..]
            .iter()
            .map(|(id, _)| *id)
            .collect();
        sent.sort_unstable();
        lacked.sort_unstable();
        assert_eq!(sent, lacked, "{ids:?}");
    }
}

/// A plan refused while its rows still arrive leaves its connection as it
/// was: a token that asks again and again costs Postgres no new session.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_commit_plan_costs_no_session() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let timings = Timings {
        stream_memory: 9 << 20,
        ..Timings::default()
    };
    let served = Served::timed(&services, timings).await;
    // 100 commits that name the same 1,023 parents, none stored: their rows
    // are 3 MiB, and the stream may hold half of one.
    let parents: Vec<ObjectId> = (0..1_023_u32)
        .map(|at| ObjectId::of(&at.to_le_bytes()))
        .collect();
    let commits: Vec<Encoded> = (0..100)
        .map(|at| commit(&parents, ObjectId::EMPTY_TREE, &at.to_string()))
        .collect();
    for some in commits.chunks(50) {
        put_many(&served.at, some).await;
    }
    let wants: Vec<ObjectId> = commits.iter().map(|(id, _)| *id).collect();
    let sql = served.store.sql().await;
    let sessions = async || {
        let rows = sql
            .query(
                "SELECT pid FROM pg_stat_activity
                 WHERE datname = current_database() AND application_name = 'reef-store'
                   AND pid <> pg_backend_pid()",
                &[],
            )
            .await
            .unwrap();
        rows.iter()
            .map(|row| row.get::<_, i32>(0))
            .collect::<std::collections::HashSet<i32>>()
    };
    let mut seen = sessions().await;
    let before = seen.len();
    for _ in 0..50 {
        let request = commits_request(&served.at.repo, &wants, &[]);
        beyond(
            &served.at.commits(request).await.unwrap_err(),
            "fetch_memory",
        );
        seen.extend(sessions().await);
    }
    // The pool may open a connection or two for what runs beside the fetches.
    assert!(
        seen.len() <= before + 4,
        "{before} sessions, {} seen",
        seen.len()
    );
    let active = sql
        .query_one(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND application_name = 'reef-store'
               AND state = 'active' AND query LIKE 'WITH RECURSIVE%'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(active.get::<_, i64>(0), 0);
    let (stopped, next) = reef_store::testing::sessions_around_a_stopped_query(
        &served.store.config,
        &served.at.repo,
        &wants,
    )
    .await;
    assert_eq!(stopped, next);
}
