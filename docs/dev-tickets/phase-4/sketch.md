# Sketch: R4.01 store protocol, R4.03 Reef object backend and R4.02 store server

The Rust crates, modules and signatures of [ADR 0127](../../adr/0127-store-protocol.md) and [ADR 0128](../../adr/0128-reef-object-backend.md), which the [R4.01](R4.01-store-protocol.md) and [R4.03](R4.03-reef-object-backend.md) briefs build on. Signatures are the contract; bodies are not shown. "0127" and "0128" are those ADRs. The order of pull requests and each one's tests are in the [README](README.md#the-order-the-foundation-lands-in) and the briefs, not here; where a brief and this sketch disagree, the brief wins and this file is fixed in the same PR. The server's crates, for [ADR 0129](../../adr/0129-store-server.md) and the [R4.02](R4.02-store-server.md) brief, are in their own section, [R4.02 store server](#r402-store-server), at the end.

## Crates

| Crate | New | Holds | May depend on | Must not link |
| --- | --- | --- | --- | --- |
| `reef-objects` | yes | The object format: encode, decode, hash, the chunker, git-id recomputation (moved from `reef-executor/src/githash.rs`) | `blake3`, `sha1dc` and `sha2` (feature `git`), `reef-error` | jj-lib, tokio, tonic, prost, rusqlite |
| `reef-pack` | yes | The local cache: packs and their locks, the SQLite index, `file_sizes`, GC, compaction, `git_map` and `git_claims` | `reef-objects`, `rusqlite`, `zstd` | jj-lib, tokio, tonic |
| `reef-api` | no | Gains `proto/reef/store/v1/*.proto`, `reef_api::store::v1`, `STORE_REVISION`, `STORE_DIGESTS`, `store_access`, `store_methods`, `STORE_FILE_DESCRIPTOR_SET`, and `reef_api::store::auth` (the server-side seam); `build.rs` gains `STORE_V1` beside `V1`, with tables of its own (`access`, `methods()` and `FILE_DESCRIPTOR_SET` stay v1 only) | as today | as today |
| `reef-sync` | yes | The store client: transport, credentials, push and fetch plans over objects, large-object parts, the epoch check, `StoreSource` | `reef-api`, `reef-client` (for `tls_connect`, made `pub`, and `Token`), `reef-error`, `reef-objects`, `reef-store-core` (limits, ref names), `reef-pack` (from PR 10b), `reef-evidence`, `tokio`, `tonic` | jj-lib, reef-lib |
| `reef-lib` | no | `jj::reef_backend` (the `Backend` impl), `jj::store_factories`, `jj::migrate`, `jj::remote_view` | adds `reef-objects`, `reef-pack` | tonic (unchanged rule) |
| `reef-daemon` | no | `sync/` (per-repository follower, clone, push, the `SourceResolver`), `evidence/witness.rs`, migration service, `db/idcolumns.rs`, DB migration `0056` | adds `reef-sync` | |
| `reef-evidence` | no | `TreeDigest::Reef`, `CommitDigest::Reef`, `witness` | unchanged | unchanged |
| `reef-executor` | no | Verifies a Reef tree with `reef-objects`; its git hashing is `reef_objects::git` | adds `reef-objects` | |
| `reef-store-testing` | yes, `publish = false` | `MemoryStore` (every `reef.store.v1` RPC in memory, over TLS on loopback) and `conformance` (`run`, `Report`, `Control`) | `reef-api`, `reef-objects`, `reef-evidence`, `tokio`, `tonic`, `rustls`, `rcgen` | jj-lib, `reef-lib`, `reef-daemon` |
| `reef-testing` | no | unchanged: it depends on no Reef crate ([0007](../../adr/0007-crate-layout.md); `crate_graph`'s `reef_testing_has_no_non_dev_reef_dependency`) | | every Reef crate |

`reef-sync` has no jj-lib so R4.02's server can use it as the client of an upstream store (R4.12). The server's auth seam is in `reef-api`, so a server that is not a client takes neither `reef-pack`, `rusqlite` nor `zstd` for two traits. `reef_lib::jj` stays the only place that names jj-lib types ([0008](../../adr/0008-jj-lib-embedding-findings.md)). The `crate_graph` test gains the "must not link" column, each new crate in `MEMBERS`, and the new edges of `reef-lib` and `reef-executor`. R4.02 adds `reef-store-core` and `reef-store`, and moves `MemoryStore`'s storage-free rules into `reef-store-core`, so `reef-store-testing` gains that edge ([R4.02 store server](#r402-store-server)).

## `reef-objects`

```rust
// id.rs
pub const ID_LEN: usize = 32;
pub const CONTEXT: &str = "reef-vcs object v1";
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectId([u8; ID_LEN]);
impl ObjectId {
    pub const ROOT_COMMIT: ObjectId;            // zeros; never stored
    pub const EMPTY_TREE: ObjectId;             // id of [0x04, 0x00]
    pub fn of(encoding: &[u8]) -> ObjectId;     // derive_key(CONTEXT, encoding)
    pub fn from_bytes(b: &[u8]) -> Result<Self, FormatError>;
    pub fn as_bytes(&self) -> &[u8; ID_LEN];
    pub fn hex(&self) -> String;
}
#[repr(u8)] pub enum Kind { Blob = 1, ChunkList = 2, Symlink = 3, Tree = 4, Commit = 5 }

// object.rs — decode checks every rule checkable from the bytes; a chunk list's child kinds
// are checked as its children are read, and by the store's COMPLETE rule (0127 decision 7).
pub const MAX_OBJECT: usize = 16 << 20;
pub const MAX_BLOB: usize = 256 << 10;          // = CHUNK_MAX
pub const MAX_WHOLE: usize = 1 << 20;           // larger objects travel as parts (0127 decision 6)
pub const LIST_FANOUT: usize = 1024;
pub enum Object<'a> {
    Blob(&'a [u8]),
    ChunkList(ChunkList),
    Symlink(&'a [u8]),
    Tree(Tree<'a>),
    Commit(Commit<'a>),
}
pub struct ChunkList { pub level: u8, pub total_size: u64, pub children: Vec<(ObjectId, u64)> }
pub struct Tree<'a> { pub entries: Vec<Entry<'a>> }
pub struct Entry<'a> { pub name: &'a str, pub value: EntryValue<'a>, pub git_mode: Option<GitMode<'a>> }
/// A non-canonical git mode's bytes, checked against its entry's type (ADR 0128, amendment of 2026-12-27).
pub struct GitMode<'a>(&'a [u8]);
pub enum EntryValue<'a> {
    File { id: ObjectId, executable: bool, size: u64 },
    Symlink(ObjectId),
    Tree(ObjectId),
    GitSubmodule(&'a [u8]),
}
pub struct Person<'a> { pub name: &'a str, pub email: &'a str, pub millis: i64, pub tz_minutes: i32 }
pub struct Commit<'a> {
    pub parents: Vec<ObjectId>,
    pub predecessors: Vec<ObjectId>,
    pub trees: Vec<ObjectId>,                   // Merge order; odd length
    pub labels: Vec<&'a str>,                   // empty, or trees.len()
    pub change_id: [u8; 16],
    pub description: &'a str,
    pub author: Person<'a>,
    pub committer: Person<'a>,
    pub git_origin: &'a [u8],
    pub signature: &'a [u8],
}
pub fn decode(encoding: &[u8]) -> Result<Object<'_>, FormatError>;
pub fn kind_of(encoding: &[u8]) -> Result<Kind, FormatError>;
impl Object<'_> {
    pub fn encode(&self, out: &mut Vec<u8>);    // decode(encode(x)) == x, encode(decode(b)) == b
    pub fn references(&self) -> impl Iterator<Item = ObjectId> + '_;   // 0128 decision 5
}
impl Commit<'_> { pub fn signed_prefix_len(encoding: &[u8]) -> Result<usize, FormatError>; }

// chunk.rs — 0128 decision 3, no crate.
pub const CHUNK_MIN: usize = 16_384;  pub const CHUNK_AVG: usize = 65_536;  pub const CHUNK_MAX: usize = 262_144;
pub const MASK_S: u64 = 0xFFFF_8000_0000_0000;  pub const MASK_L: u64 = 0xFFFE_0000_0000_0000;
pub const GEAR_CONTEXT: &str = "reef-vcs 2026-12-24 fastcdc gear v1";
pub static GEAR: [u64; 256];                    // generated by build.rs from GEAR_CONTEXT; GEAR[0] = 0x7b1b369728e310fb (0128 decision 3)
pub fn cut(data: &[u8]) -> usize;               // reads at most CHUNK_MAX bytes
/// Feeds content in, emits every object of the file in write order (blobs, then lists bottom-up).
/// Calls `cut` only with at least CHUNK_MAX bytes buffered or at the end, so any slicing of
/// the input gives the same objects (the slicing-invariance test).
pub struct FileWriter<F: FnMut(ObjectId, &[u8]) -> Result<(), E>, E> { /* buffer < 2 × CHUNK_MAX, list levels */ }
impl<F, E> FileWriter<F, E> {
    pub fn new(emit: F) -> Self;
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), E>;
    pub fn finish(self) -> Result<(ObjectId, u64), E>;     // the FileId and the size
}
pub fn file_id(content: impl std::io::Read) -> std::io::Result<(ObjectId, u64)>; // executor, fsck

// git.rs (feature "git") — moved from reef-executor/src/githash.rs, generalized over the hash kind.
// tree_id and commit_id are fallible as in githash.rs: a detected SHA-1 collision is an error,
// never a digest (brief decision 2; the sketch's first draft dropped the error).
pub enum GitHash { Sha1, Sha256 }
pub type ObjectId = Vec<u8>;                    // 20 bytes for SHA-1, 32 for SHA-256
pub enum Mode { File, Executable, Symlink, Submodule }
pub enum TreeError { BadPath(String), Clash(String), Collision(String), BadId(String) } // + Classify
impl GitHash { pub fn id_len(self) -> usize; pub fn parse_hex(self, text: &str) -> Result<ObjectId, TreeError>; }
pub fn hex(id: &[u8]) -> String;
pub fn parse_hex(text: &str) -> Result<ObjectId, TreeError>;             // 40 hex, SHA-1
pub fn blob_id(kind: GitHash, content: impl std::io::Read) -> std::io::Result<ObjectId>;
pub fn tree_id(kind: GitHash, entries: &[GitEntry<'_>]) -> Result<ObjectId, TreeError>; // git order and modes
pub fn commit_id(kind: GitHash, git_origin: &[u8]) -> Result<ObjectId, TreeError>;
pub fn origin_tree(git_origin: &[u8]) -> Result<Vec<u8>, FormatError>;    // the `tree` header
pub fn origin_signature(kind: GitHash, git_origin: &[u8]) -> Option<(Vec<u8>, Vec<u8>)>; // (sig with line ends, data without gpgsig/gpgsig-sha256)
// The streaming helpers the executor uses, kept from githash.rs:
pub struct GitEntry<'a> { pub name: &'a [u8], pub mode: u32, pub id: &'a [u8] }
pub struct BlobHasher;
impl BlobHasher { pub fn new(kind: GitHash, size: u64) -> Self; pub fn update(&mut self, bytes: &[u8]); pub fn finish(self, what: &str) -> Result<ObjectId, TreeError>; }
pub fn file_blob_id(kind: GitHash, path: &Path) -> std::io::Result<Result<ObjectId, TreeError>>;
pub struct TreeBuilder;
impl TreeBuilder { pub fn new(kind: GitHash) -> Self; pub fn add(&mut self, path: &str, mode: Mode, id: ObjectId) -> Result<(), TreeError>; pub fn finish(&self) -> Result<ObjectId, TreeError>; }
pub fn disk_tree_id(kind: GitHash, root: &Path, submodules: &[(String, ObjectId)]) -> std::io::Result<Result<ObjectId, TreeError>>;
pub fn components(path: &str) -> Result<Vec<&str>, TreeError>;
```

## `reef-pack`

```rust
/// One per backend instance; several may share a directory, in one process or more.
pub struct ObjectCache {
    /* dir, writer: Mutex<PackWriter> (its own pack, held under File::try_lock for its life),
       pending: RwLock<HashMap<ObjectId, Arc<[u8]>>>, refreshes: Mutex<Vec<ObjectId>>,
       readers: Pool<Connection> */
}
pub struct Stat { pub kind: Kind, pub raw_len: u32, pub on_store: bool, pub added_at_ms: i64 }

impl ObjectCache {
    pub fn init(dir: &Path) -> Result<Self, CacheError>;          // writes format, creates the index
    /// Recovers only packs whose lock it can take (0128 decision 9).
    pub fn open(dir: &Path) -> Result<Self, CacheError>;
    /// The only way in. Hashes, decodes, appends (or queues a refresh). Records file sizes.
    /// Never trusts a caller's id.
    pub fn insert(&self, encoding: &[u8], on_store: bool) -> Result<ObjectId, CacheError>;
    /// This machine's own write (`write_file`, `write_tree`): verifies exactly as `insert`, and
    /// records a tree's file-entry sizes (brief decision 10 and PR 5's trap 3).
    pub fn insert_local(&self, encoding: &[u8], on_store: bool) -> Result<ObjectId, CacheError>;
    /// Decoded and re-hashed. Ok(None): not here.
    pub fn get(&self, id: &ObjectId) -> Result<Option<Arc<[u8]>>, CacheError>;
    pub fn stat(&self, id: &ObjectId) -> Result<Option<Stat>, CacheError>;
    pub fn file_size(&self, id: &ObjectId) -> Result<Option<u64>, CacheError>;
    pub fn set_file_size(&self, id: &ObjectId, size: u64) -> Result<(), CacheError>;  // from content
    pub fn flush(&self) -> Result<(), CacheError>;
    pub fn clear_count(&self) -> Result<ClearCount, CacheError>;   // read before asking a store anything
    /// In batches; `false` and nothing left marked when the count is no longer `since`.
    pub fn mark_on_store(&self, ids: &[ObjectId], since: ClearCount) -> Result<bool, CacheError>;
    pub fn clear_on_store(&self) -> Result<ClearCount, CacheError>; // raises the count in the same transaction
    /// Ids reachable from `roots` by references, present here, with on_store = 0. Push's candidate set.
    pub fn local_only(&self, roots: &[ObjectId]) -> Result<Vec<ObjectId>, CacheError>;
    pub fn gc(&self, heads: &[ObjectId], keep_newer_ms: i64) -> Result<GcStats, CacheError>;
    pub fn backup_to(&self, dest: &Path) -> Result<BackupStats, CacheError>;   // index, then packs to length
    pub fn rebuild_index(dir: &Path) -> Result<RebuildStats, CacheError>;
    pub fn git_map(&self) -> GitMap<'_>;
}
pub struct GcStats { pub marked: u64, pub deleted: u64, pub partial: bool, pub packs_compacted: u32 }
#[repr(u8)] pub enum MapKind { File = 1, Symlink = 3, Tree = 4, Commit = 5 }
/// `git_map` (checked pairings, at most one per git id and kind) and `git_claims` (from origins),
/// two tables (0128 decision 15).
pub struct GitMap<'a> { /* the same index database */ }
pub enum Recorded { New, Same, RefusedSecond { kept: ObjectId } }   // the first checked pairing wins
impl GitMap<'_> {
    /// Only after this machine checked the pairing; removes the matching claim. A second
    /// checked pairing for the same git id is refused, stays a claim, and is logged.
    pub fn record_checked(&self, kind: MapKind, git_id: &[u8], reef: &ObjectId) -> Result<Recorded, CacheError>;
    /// Written by insert for a commit with a git_origin; never read to resolve, alias or export.
    pub fn record_claim(&self, kind: MapKind, git_id: &[u8], reef: &ObjectId) -> Result<(), CacheError>;
    /// Checked rows only.
    pub fn to_reef(&self, kind: MapKind, git_id: &[u8]) -> Result<Option<ObjectId>, CacheError>;
    pub fn claims(&self, kind: MapKind, git_id: &[u8]) -> Result<Vec<ObjectId>, CacheError>;
    pub fn to_git(&self, kind: MapKind, reef: &ObjectId) -> Result<Vec<Vec<u8>>, CacheError>;   // checked only
}

/// The seam R4.04 fills (0128 decision 13).
pub enum Closure { Exact, Trees, Files }
pub struct Want { pub ids: Vec<ObjectId>, pub closure: Closure, pub path_prefixes: Vec<String>, pub have: Vec<ObjectId> }
pub trait ObjectSink: Send + Sync {
    /// `complete`: becomes on_store. PR 11's source passes false and marks as "Marking `on_store`" says.
    fn put(&self, encoding: &[u8], complete: bool) -> Result<ObjectId, CacheError>;
}
pub trait ObjectSource: Send + Sync + std::fmt::Debug {
    /// Delivers to `sink`; returns the ids the remote does not have. Runs on any executor.
    fn fetch<'a>(&'a self, want: Want, sink: &'a dyn ObjectSink)
        -> Pin<Box<dyn Future<Output = Result<Vec<ObjectId>, SourceError>> + Send + 'a>>;
}
impl ObjectSink for ObjectCache { /* insert(encoding, complete) */ }
// `testing` feature (brief decision 4): `testing::CrashPoint` and `testing::HookPoint` are the
// deterministic abort and pause points; enabled only from dev-dependencies, never in a release.
```

## `reef_lib::jj`

```rust
// reef_backend/mod.rs
#[derive(Debug)]
pub struct ReefBackend { cache: Arc<ObjectCache>, source: Option<Arc<dyn ObjectSource>>, permits: Semaphore /* 64 */ }
impl ReefBackend {
    pub const NAME: &'static str = "reef";
    pub fn init(store_path: &Path, source: Option<Arc<dyn ObjectSource>>) -> Result<Self, BackendInitError>;
    pub fn load(store_path: &Path, source: Option<Arc<dyn ObjectSource>>) -> Result<Self, BackendLoadError>;
    pub fn cache(&self) -> &Arc<ObjectCache>;
}
#[async_trait] impl Backend for ReefBackend { /* 0128 decision 7 */ }
// reef_backend/convert.rs: jj backend::{Commit, Tree, TreeValue} <-> reef_objects::{Commit, Tree, EntryValue};
// write_tree's sizes come from ObjectCache::file_size, else the root object.

// factories.rs
pub struct RemoteConfig { pub name: String, pub url: String, pub repository: String, pub fingerprint: Option<String> }
pub trait SourceResolver: Send + Sync { fn resolve(&self, remote: &RemoteConfig) -> Option<Arc<dyn ObjectSource>>; }
pub fn store_factories(sources: Arc<dyn SourceResolver>) -> StoreFactories;  // defaults + "reef"
pub enum BackendKind { Git, Reef }
impl Repo { pub fn backend_kind(&self) -> BackendKind; pub fn reef_cache(&self) -> Option<Arc<ObjectCache>>; }

// workspace.rs: Resolved gains where an old id came from (0128 decision 15)
pub struct Resolved { pub commit_id: CommitIdHex, pub change_id: ChangeIdHex, pub resolved_from: Option<ResolvedFrom> }
pub enum ResolvedFrom { Git }

// remote_view.rs — the store's refs as jj remote bookmarks, in one transaction the caller commits.
// Refuses, with STORE_INCOMPLETE, a target the cache cannot walk to the root or an indexed commit,
// and a change ref whose commit carries another change id (0127 decision 8); imports nothing then.
pub struct RemoteRefs { pub remote: String, pub bookmarks: Vec<(String, Option<CommitId>)>, pub heads: Vec<CommitId> }
pub fn import_remote_refs(tx: &mut Transaction, refs: &RemoteRefs) -> Result<ImportStats, RemoteViewError>;

// git_check.rs — 0128 decision 15: on demand, one commit or tree, never a history
/// Checks the claims for `git_id` in order (reachable from trunk(), then any bookmark, then the rest,
/// by id), recording the first that passes. Reads the commit and its parents (local) and recomputes
/// one tree's git id, fetching that tree's files through the source on a lazy repository.
pub async fn check_claims(repo: &Repo, kind: MapKind, git_id: &[u8]) -> Result<Option<ObjectId>, CheckError>;

// op_heads.rs — the op-heads store of a Reef repository, in a directory the git store's does not use,
// so that a jj process that loaded the git store before the swap fails instead of writing (PR 9c).

// migrate.rs (objects and operations, PR 9e) and migrate/swap.rs (PR 9f) — 0128 decision 14
pub struct MigrateOptions { pub progress: Box<dyn FnMut(MigrateProgress) + Send> }
pub enum MigrateStep {
    Objects, Operations, Swapping, Swapped, WorkingCopies, DaemonState,
    UndoSwapping, UndoSwapped, UndoDaemonState,
}
// Recovery at Swapping reads which of .jj/repo, .jj/repo.migrating, .jj/repo.git-backend exist;
// at UndoSwapping, which of .jj/repo, .jj/repo.git-backend, .jj/repo.reef-undone exist.
/// `.jj/reef-migration.json`.
pub struct MigrationJournal {
    pub step: MigrateStep,
    pub owner: String,                       // the state directory's instance id; others refuse it
    pub old_head: OperationIdHex, pub new_head: OperationIdHex,
    pub rewritten: Vec<(OperationIdHex, OperationIdHex)>,      // as GcOutcome.rewritten
    pub workspaces: Vec<PathBuf>,                               // each .jj/working_copy rebound
}
/// Steps 1 to 4; step 5 is the daemon's, from the returned journal.
pub async fn migrate_to_reef(git_repo: &Repo, opts: MigrateOptions) -> Result<Migrated, MigrateError>;
pub fn resume_migration(root: &Path) -> Result<Option<MigrationJournal>, MigrateError>;   // at daemon start
pub async fn undo_migration(root: &Path, journal: &MigrationJournal) -> Result<(), MigrateError>; // MIGRATION_NOT_UNDOABLE
pub fn finish_migration(root: &Path) -> Result<(), MigrateError>;   // renames to .jj/repo.git-deleting, then deletes it and *.git-backend
pub struct Migrated { pub journal: MigrationJournal, pub commits: u64, pub trees: u64, pub files: u64 }
/// Rewrites TreeState.tree_ids through git_map and Checkout.operation_id through the rewrite list.
fn rebind_working_copy(state_path: &Path, map: &GitMap<'_>, rewritten: &HashMap<OperationId, OperationId>) -> io::Result<()>;
```

## `reef-sync`

The client, as PR 10a built it:

```rust
pub struct StoreRemote { pub url: RemoteUrl, pub pin: Option<String> }
/// A token with the URL and pin it was given for: it is sent nowhere else.
pub struct Credential { pub remote: StoreRemote, pub token: Token }
pub struct Store { /* one channel, the token, and GetStoreInfo's limits, never over the protocol's */ }
impl Store {
    pub async fn connect(remote: &StoreRemote, credential: &Credential) -> Result<Store, SyncError>;
    pub fn info(&self) -> &StoreInfo;
    pub async fn create_repository(&self, name: &str, default_bookmark: &str) -> Result<RepositoryInfo, SyncError>;
    /// Refuses a repository with another id than `id`.
    pub async fn repository(&self, id: &str, positions: Arc<dyn PositionBook>) -> Result<Repository, SyncError>;
}
impl Repository {
    pub async fn info(&self) -> Result<RepositoryInfo, SyncError>;
    pub async fn check_objects(&self, ids: &[ObjectId]) -> Result<Vec<ObjectState>, SyncError>;
    /// In order, in batches within the store's limits, an object over 1 MiB in parts from a probe's
    /// `received`. It marks nothing and orders nothing.
    pub async fn put_objects(&self, objects: &[Vec<u8>]) -> Result<Vec<ObjectState>, SyncError>;
    pub async fn list_refs(&self, bookmarks: &[String], change_ids: &[String]) -> Result<RefList, SyncError>;
    pub async fn update_refs(&self, updates: &[RefUpdate], description: &str, agent: &str) -> Result<Updated, SyncError>;
    pub async fn list_store_operations(&self, after_sequence: u64) -> Result<Vec<StoreOperation>, SyncError>;
    pub async fn subscribe(&self, after_sequence: Option<u64>, bookmarks: &[String], change_ids: &[String]) -> Result<Subscription, SyncError>;
    pub async fn put_attestations(&self, rows: &[NewAttestation]) -> Result<Vec<String>, SyncError>;
    pub async fn list_attestations(&self, query: AttestationQuery) -> Result<Vec<StoredAttestation>, SyncError>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Position { pub epoch: u64, pub sequence: u64 }
/// 0127 decision 13. An answer is compared with what `saved` returned when its request was sent:
/// a lower epoch or sequence is STORE_ROLLED_BACK, a higher epoch STORE_RESTORED. `advance` keeps
/// the higher sequence of one epoch and changes nothing else.
pub trait PositionBook: Send + Sync {
    fn saved(&self) -> Result<Option<Position>, BoxError>;
    fn advance(&self, position: Position) -> Result<(), BoxError>;
}
```

**A lost `UpdateRefs` answer** (0127's amendment of 2026-12-29). `update_refs` keeps the repository's `epoch` and `head_sequence` before the first request. After a request with no usable answer it asks `GetRepository`, checks the epoch, and pages `ListStoreOperations` after that sequence. An operation that changed only the call's refs as the call asked, with every update that moves a ref, is success. Else, once the listing's `head_sequence` reaches the head `GetRepository` answered, an operation naming one of the refs is `REF_MOVED`, and nothing is sent again, and if none does the call is sent again. A log that cannot be read or never reaches that head is an unknown outcome. Sending again on the answer alone could undo another writer's revert; `updated_sequence` was not used, since a push's last call also deletes refs, and a deleted ref has none. A first request delayed past the log read remains a known limit.

PR 10b adds the push, and PR 11 the fetches:

```rust
/// `expected` is what the caller last saw, never a value just read from the store.
pub struct Push { pub key: RefKey, pub expected: Option<ObjectId>, pub new: ObjectId, pub force: bool,
    pub description: String, pub agent: String }
/// `reached`: the unmarked objects `new` reaches; `epoch`: of the answer that showed the ref at `new`.
pub struct Pushed { pub epoch: u64, pub reached: Vec<ObjectId> }
/// One per ref of a remote. An id is forgotten only once a bookmark has been seen under it.
pub trait PushHost: Send + Sync {
    fn staging_ids(&self) -> Result<Vec<PushId>, BoxError>;
    fn save_staging_id(&self, id: PushId) -> Result<(), BoxError>;    // before its bookmark exists
    fn staging_under(&self, id: PushId) -> Result<(), BoxError>;      // before each later create or move
    fn forget_staging_ids(&self, ids: &[PushId]) -> Result<(), BoxError>;
    fn clear_marks(&self) -> Result<(), BoxError>;                    // and keep the new count
    fn new_staging_id(&self) -> PushId;                               // random
}
impl Repository {
    /// PR 10b: `ObjectCache::upload_order` (children first, stopping at `on_store` rows; not
    /// `local_only`, whose ids are in id order) → CheckObjects → put_objects, staging under
    /// `reef/push/` on an unanchored quota → one UpdateRefs. It marks nothing.
    pub async fn push(&self, cache: &ObjectCache, host: &dyn PushHost, push: &Push)
        -> Result<Pushed, PushError>;
    /// PR 11. FetchCommits; resumes on its own; reassembles parts; stages the stream in a temporary file
    /// under .jj/repo/store/reef/, then inserts only commits reachable from `want` (0127 decision 6),
    /// with on_store 0; returns the wants the store lacks.
    pub async fn fetch_commits(&self, want: &[ObjectId], have: &[ObjectId], sink: &dyn ObjectSink)
        -> Result<Vec<ObjectId>, SyncError>;
    pub async fn fetch_objects(&self, want: Want, sink: &dyn ObjectSink) -> Result<Vec<ObjectId>, SyncError>;
}

/// PR 11.
#[derive(Debug)] pub struct StoreSource { /* repository, tokio Handle */ }
impl ObjectSource for StoreSource { /* one FetchObjects per call; R4.04 replaces the policy */ }
```

**Marking `on_store`** (PR 10c). A `COMPLETE` answer is promised only until `retained_until`, so it marks nothing. Only an `UpdateRefs` answer for a real ref, never a staging bookmark, marks, since it carries the epoch. The index counts the clears (`mark_clears`): a push reads the count before its first request and again from its own clear, and `mark_on_store` marks nothing once the count moved, whichever daemon or command cleared. A stop clears first and saves `stopped` second. PR 11's fetch inserts with `false` and marks with a count read before its first request.

`ResetStorePosition` (PR 11) calls `ListRefs`, takes `applied_sequence` from its `head_sequence`, sets `attestation_sequence` to 0, pushes again what the store lost, and saves the new baseline.

## `reef_api::store::auth`

```rust
// Server-side seam of 0127 decision 4, for R4.02 and MemoryStore.
pub struct Caller { pub token_id: String, pub identity_id: Option<String>, pub scope: Scope }
pub enum Scope { Read, Write, Admin }
pub trait Authenticator: Send + Sync { fn authenticate(&self, bearer: &str) -> Result<Caller, AuthError>; }
pub trait Authorizer: Send + Sync {
    fn allow(&self, caller: &Caller, repository_id: Option<&str>, access: reef_api::Access, method: &str) -> Result<(), AuthError>;
}
pub struct ScopeAuthorizer;   // R4.01's only implementation
```

## `reef-evidence`

```rust
// statement.rs, provenance.rs
pub enum TreeDigest { Git(String), Reef(String) }     // key gitTree or reefTree; the key, not the length, decides
pub enum CommitDigest { Git(String), Reef(String) }   // gitCommit or reefCommit

// witness.rs — 0127 decision 11; pure, beside session.rs
pub const WITNESS_PREDICATE_TYPE: &str = "urn:reef-vcs:witness:v1";
pub const MAX_WITNESS_ENVELOPE: usize = 4096;
pub enum WitnessKind { ReefDaemon, ReefStore }
/// What a signer states. Input to sign_witness only.
pub struct WitnessStatement { pub attestation: String /* SHA-256 hex */, pub witnessed_on: Timestamp, pub kind: WitnessKind }
/// The key id is the signing key's, computed; the caller cannot name another.
pub fn sign_witness(statement: &WitnessStatement, key: &SigningKey) -> Result<Envelope, Invalid>;
/// Only check_witness constructs one: fields are private, read through getters.
pub struct CheckedWitness { attestation: String, witnessed_on: Timestamp, kind: WitnessKind, key_id: String }
impl CheckedWitness {
    pub fn attestation(&self) -> &str; pub fn witnessed_on(&self) -> Timestamp;
    pub fn kind(&self) -> WitnessKind; pub fn key_id(&self) -> &str;   // SHA-256(spki), computed
}
/// Envelope, signature under `spki`, subject equal to `attestation_id`, and the predicate's keyId
/// and the envelope's keyid both equal SHA-256(spki).
pub fn check_witness(envelope: &[u8], spki: &[u8], attestation_id: &str) -> Result<CheckedWitness, Invalid>;
/// A key's status at the moment of judgement: trusted for witnessing, with its life
/// [created_at, retired_at); retired keys keep their life; a revoked key is never returned.
pub struct WitnessKey { pub key_id: String, pub created_at: Timestamp, pub retired_at: Option<Timestamp> }
/// Called at every judgement (0057 decision 6 as amended), never once at import:
/// min(received, earliest witnessed_on among `witnesses` for `attestation_id` whose key `trusted`
/// returns now, inside that key's life). A witness for another attestation is ignored.
pub fn witness_time(attestation_id: &str, witnesses: &[CheckedWitness],
                    trusted: &dyn Fn(&str) -> Option<WitnessKey>, received: Timestamp) -> Timestamp;
```

## `reef-daemon`

```text
src/sync/mod.rs        Sync: one follower task per (repository, remote); owns their Store connections
src/sync/follow.rs     SubscribeStoreOperations (epoch check) → fetch_commits → a repository-thread job
                       that calls jj::import_remote_refs and commits one operation (attribute
                       reef.store-operation); on STORE_ROLLED_BACK or STORE_RESTORED stops until
                       ResetStorePosition
src/sync/clone.rs      CloneRepository
src/sync/push.rs       push_objects, update_refs, then records the one remote bookmark it moved
src/sync/attest.rs     after the ref: sends the attestations the remote is owed, each with the
                       witnesses stored for it (attestation_witnesses)
src/landing/           LandChange's request id: a lock per (caller, request_id), then landing_requests
                       looked up before judging or queueing (0127 decision 14)
src/evidence/witness.rs  signs this daemon's witness when an attestation row is added (current
                       authority key, at the row's added_at), and at upgrade for older rows
                       added at or after that key's created_at; witness_time at every judgement
src/sync/resolver.rs   impl SourceResolver: remote.toml → StoreSource on the daemon's runtime
src/maintenance/migrate.rs   MigrateRepository: locks, jj::migrate_to_reef, 0128 decision 16's transaction
                       driven by db::idcolumns with the meta row reef-migration/<repo id>, undo, finish,
                       resume at start
src/db/idcolumns.rs    ID_COLUMNS: &[IdColumn { table, column, shape: One | List | Joined | BlobKey | Json of
                       Commit | Tree | Blob | Operation | ConflictId, at_migration: Map |
                       MapCheckedPairs | Keep | Drop, read_with_current: the functions that
                       compare a Keep value with a current id }], NON_ID_COLUMNS: &[(&str,
                       &[&str])]; test `every_column_is_classified` applies every migration and
                       checks pragma_table_xinfo. Test-only until PR 9f reads it
src/db/migrations/0056_store_remotes.sql
```

The migration's DDL is 0128 decision 12's (`store_remotes`, `evidence.digest`, `landing_requests`, `attestation_witnesses`), all of it in R4.01's PR 1, since a merged migration is never edited.

`repositories` gains no column: `.jj/repo/store/type` is the only record of the backend.

`reef.api.v1` additions, each at an API revision: `LandChangeRequest.request_id = 8`, `Landing.receipt = 29`, `RepositoryService.ResetStorePosition` (revision 79, PR 1; its messages are in 0127 after the schema sketch); `RepositoryService.CloneRepository` (with `default_bookmark` for `--create`) and `MaintenanceService.MigrateRepository` (ADMIN, server streams), `Repository.backend = 5` (read from the loaded backend), `Evidence.tree_digest = 21`, `ProvenanceRecord.commit_digest = 16`, `JobSpec.tree_digest = 11`; `EXECUTOR_PROTOCOL = 2`; `MaintenanceService.CheckRepository` (`reef fsck`, PR 12). Response metadata `reef-resolved-from` is documented beside `reef-agent`.

## Who owns what

| State | Owner (the only writer) | Where | Others see it through |
| --- | --- | --- | --- |
| Object bytes, local | `reef_pack::ObjectCache`, each pack by the instance holding its lock | `.jj/repo/store/reef/packs/` | `ReefBackend`; `reef-sync` via `insert`, `get` |
| Object index, `on_store`, `file_sizes`, `git_map`, `git_claims` | `ObjectCache` | `.jj/repo/store/reef/index.sqlite3` | `stat`, `file_size`, `local_only`, `GitMap` |
| Which backend | jj, at init | `.jj/repo/store/type` | `store_factories`, `Repo::backend_kind` |
| Which store a repository follows | clone or migration, once | `.jj/repo/store/reef/remote.toml` | `SourceResolver`, `Sync` |
| Store credentials | `reef repo clone`, `migrate` | `<state>/store-tokens.toml` | `Sync` |
| How far the store's log is applied, its epoch and sequence | `sync::follow` | `reef.sqlite3` `store_remotes` | `PositionBook`, status reads |
| Operation log, local bookmarks, working copies | jj, on the repository thread ([0012](../../adr/0012-daemon-process-model-and-threading.md)); migration rewrites them once | `.jj/repo/op_store`, `op_heads`, `<ws>/.jj/working_copy` | unchanged |
| The store's bookmarks as last seen | `jj::import_remote_refs`, and `Repo::record_remote_bookmark` for the one a push moved | the jj view's remote bookmarks for the remote | revsets, `ListChanges` |
| Commit index | jj's default index, derived | `.jj/repo/index` | unchanged |
| Migration progress | `jj::migrate`, then the daemon's step 5 | `.jj/reef-migration.json` (deleted when done), naming the state directory that owns it; `reef.sqlite3` `meta` row `reef-migration/<repo id>` | `resume_migration`, before the repository opens at start |
| The values step 5 replaced | the daemon's step 5 and undo | `reef.sqlite3` `migration_undo`, until `--finish` | `--undo` |
| The kept git backend | `MigrateRepository`; deleted only by `--finish`, under the name `.jj/repo.git-deleting` | `.jj/repo.git-backend` | `--undo`; GC skips the repository while it is there |
| Which `reef.sqlite3` columns hold ids | `db/idcolumns.rs` | source | migration, the schema test |
| Shared refs, the store log, attestation sequences, epochs (one per repository, 0129 decision 8) | the store (R4.02) | Postgres, with the ledger of shown positions and the ownership fence in its bucket | `reef.store.v1` |
| Objects, remote | the store | object storage | `ObjectService` |
| Lifecycle of a change with a store ref | the store | its log attributes | mirrored into `lifecycle` by R4.07 |
| Evidence and provenance envelopes, with witnesses | whoever signed; stored by daemon and store; this daemon's witness by `evidence::witness` when a row is added | `reef.sqlite3` (`attestation_witnesses`); the store | `AttestationService`; `witness_time` at each judgement |
| Eviction state | R4.04 | columns of `packs` and a table of whole closures in `index.sqlite3` | not in R4.03 |
| Landing request ids, 24 hours | the landing service, under a lock per (caller, request id) | `reef.sqlite3` `landing_requests` | `LandChange` |

Rules that follow: only a checked pairing resolves an old id or aliases evidence, and a claim never shadows one; nothing but `ObjectCache::insert` writes a pack, and nobody scans, truncates or compacts a pack whose lock another instance holds; nothing but `import_remote_refs` and `record_remote_bookmark` writes a remote bookmark for a store; the daemon never writes a store ref except through `UpdateRefs`, and imports nothing from a response the position check refuses or a ref `import_remote_refs` cannot walk; `Backend::gc` never calls the network; R4.04 evicts only what `ConfirmObjects` answers `ANCHORED`, never what was written on the machine; after a partial walk only `on_store` rows are collected, and from R4.03's PR 11 nothing is. The store's own state and its owners are in [R4.02's table](#who-owns-each-piece-of-state).

## R4.02 store server

The crates, modules and signatures of [ADR 0129](../../adr/0129-store-server.md), which the [R4.02 brief](R4.02-store-server.md) builds on. "0129" is that ADR. Signatures are the contract; bodies and private helpers are not shown. `v1` is `reef_api::store::v1`, `Status` is `tonic::Status`, and `ObjectId` and `Kind` are `reef_objects`'s. The order of pull requests and each one's tests are in the brief.

### Crates

| Crate | New | Holds | May depend on | Must not link |
| --- | --- | --- | --- | --- |
| `reef-store-core` | yes, publishable | The protocol's storage-free rules: limits, names, errors, tokens, object verification and edge rules, `ClosureWalk`, `RefPlan`, fetch planners and framers, subscription checks, the attestation check and merge, `NotImplementedLayer` | `reef-api`, `reef-objects`, `reef-evidence` (`sigstore`), `tonic`, `prost`, `prost-types`, `ring`, `blake3`, `tower`, `http` | `NOT_IN_STORE_CORE`: the jj crates, `reef-lib`, `reef-daemon`, `reef-pack`, `reef-broker`, `reef-client`, `rusqlite`, `gix`, `tokio-postgres`, `postgres-protocol`, `deadpool-postgres`, `prometheus-client`, `rustls`, `tokio-rustls`, `rcgen`, `quick-xml`; and `NO_TLS_BACKEND` |
| `reef-store` | yes, publishable, binary `reef-store` | The server: Postgres, the bucket, the chained ledger, the ownership fence, the feed, the collector, keys, tokens, TLS and PROXY protocol, the ops listener, the CLI | `reef-api`, `reef-broker`, `reef-client` (logging), `reef-error`, `reef-evidence`, `reef-objects`, `reef-store-core`, `tokio-postgres`, `deadpool-postgres`, `prometheus-client`, `hyper`, `hyper-util` (`client-legacy`, `http1`), `tokio-rustls`, `quick-xml`, `rcgen`, `ring` | the jj crates, `reef-lib`, `reef-daemon`, `reef-pack`, `rusqlite`, `gix`, `reef-store-testing`, `reef-testing`; `NO_TLS_BACKEND`; any `publish = false` crate |
| `reef-store-testing` | no | `MemoryStore` as an adapter over the core; `conformance`, plus `run_only` | adds `reef-store-core` | as today |

`crate_graph.rs` changes:
- `MEMBERS` goes from 17 to 18 with PR 1 and to 19 with PR 2a.
- Each part of the server pins the Reef edges its code uses; `reef-store`'s row starts at `reef-error` alone.
- `crate_edges` gains the two new rows and `reef-store-testing`'s new edge.
- `NOT_IN_STORE_CORE` and three new tests: `reef_store_core_links_no_storage_tls_or_jj`, which uses `assert_unreachable_but` with `reef-api`, `reef-error`, `reef-evidence` and `reef-objects` allowed; `reef_store_links_no_jj_or_daemon`; and `store_crates_reach_no_unpublished_crate`.
- `tls_is_ring_only`'s roots gain both crates.

The core's list names no crate that its `reef-api` edge already reaches (tonic, hyper, `hyper-util`, h2, axum, tower, tokio). Neither new crate is in `default-members` until PR 7, just as `reef-store-testing` is not.

### `reef-store-core`

```
crates/reef-store-core/src/
  lib.rs      limits.rs   names.rs   errors.rs   tokens.rs
  objects.rs  closure.rs  refs.rs    fetch.rs    log.rs
  attest.rs   grpc.rs
```

```rust
// limits.rs: memory.rs:49-87, made pub. RETAIN_FLOOR_MS replaces RETAIN_MS.
pub const MAX_OBJECT: usize = 16 << 20;        pub const MAX_PART: usize = 1 << 20;
pub const MAX_BATCH_BYTES: usize = 3 << 20;    pub const MAX_BATCH_ENTRIES: usize = 4096;
pub const MAX_CHECK_IDS: usize = 10_000;       pub const MAX_COMMIT_IDS: usize = 1024;
pub const MAX_HAVE_IDS: usize = 16;            pub const MAX_ATTESTATIONS: usize = 50;
pub const MAX_WITNESSES: usize = 16;           pub const MAX_RESPONSE_WITNESSES: usize = 4;
pub const MAX_REF_UPDATES: usize = 1000;       pub const MAX_METADATA_ENTRIES: usize = 20;
pub const MAX_DESCRIPTION_BYTES: usize = 1024; pub const MAX_AGENT_BYTES: usize = 256;
pub const RETAIN_FLOOR_MS: i64 = 86_400_000;   pub const KEEPALIVE_MS: i64 = 15_000;
pub const MAX_BEHIND: u64 = 10_000;            pub const PAGE_DEFAULT: usize = 100; pub const PAGE_MAX: usize = 1000;
pub const FRAME_OPERATIONS: usize = 1000;      pub const FRAME_BYTES: usize = 1 << 20;

// names.rs
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RefKey { Bookmark(String), ChangeId(String) }   // Ord = the refs table's (kind, name COLLATE "C")
impl RefKey {
    pub fn label(&self) -> String;  pub fn wire(&self) -> v1::Ref;
    pub fn from_wire(wire: &v1::Ref) -> Option<RefKey>;
    pub fn kind(&self) -> i16;      pub fn name(&self) -> &str;     // 1 bookmark, 2 change id
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RepoId(pub u64);                                        // Display/FromStr: 16 lowercase hex
impl RepoId { pub fn as_i64(self) -> i64; pub fn from_i64(v: i64) -> RepoId; }
pub enum RepositoryRef<'a> { Id(RepoId), Name(&'a str) }           // an id first, then a name (memory.rs:296)
pub fn repository_ref(text: &str) -> RepositoryRef<'_>;
pub fn is_repository_name(name: &str) -> bool;  pub fn is_bookmark_ref(name: &str) -> bool;
pub fn is_lower_hex(text: &str, len: usize) -> bool;  pub fn parse_object_id(hex: &str) -> Option<ObjectId>;
pub fn parse_change_id(hex: &str) -> Option<[u8; 16]>;  pub fn visible_agent(agent: &str) -> bool;
pub fn special(id: ObjectId) -> bool;                              // ROOT_COMMIT or EMPTY_TREE
pub fn hash_hex(bytes: &[u8]) -> String;  pub fn hex_of(bytes: &[u8]) -> String; // ring SHA-256, and lowercase hex

// errors.rs: memory.rs:935-1010 and the per-module builders, in one place.
pub fn failure(code: tonic::Code, kind: reef_api::v1::ErrorKind, reason: &str, message: impl Into<String>,
               metadata: BTreeMap<String, String>) -> Status;
pub fn repository_not_found(reference: &str) -> Status;
pub fn invalid_argument(reason: &str, message: impl Into<String>, metadata: BTreeMap<String, String>) -> Status;
pub fn conflict(reason: &str, message: impl Into<String>, metadata: BTreeMap<String, String>) -> Status;
pub fn ref_moved(moved: &[(RefKey, String)]) -> Status;              // the first 20, and moved_count
pub fn objects_missing(missing: &[ObjectId], invalid: &[ObjectId]) -> Status;
pub fn store_restored(epoch: u64) -> Status;  pub fn too_far_behind(head: u64) -> Status;
pub enum Bound { Connection, Token, Replica }
pub fn too_many_subscriptions(limit: usize, bound: Bound) -> Status;   // UNAVAILABLE; metadata limit and bound, 0129 decision 9
pub fn unavailable_cause(cause: &str, retry_after_ms: u64) -> Status;  // metadata cause: not_owner, repository_blocked
pub fn exhausted(limit: &str, retry_after_ms: u64) -> Status;       // RESOURCE_EXHAUSTED, empty reason
pub fn unavailable(retry_after_ms: u64) -> Status;
pub fn invalid_page_token() -> Status;  pub fn invalid_resume_token() -> Status;

// tokens.rs: one opaque format for page and resume tokens.
#[derive(Clone, Copy, PartialEq, Eq)] pub struct Fingerprint(u64);
pub fn fingerprint(parts: &[&[u8]]) -> Fingerprint;                 // memory.rs:905
pub enum Cursor { Sent(u64), AfterSequence(u64), AfterRef(RefKey) }
pub fn make(fp: Fingerprint, cursor: &Cursor) -> String;
pub fn parse(token: &str, fp: Fingerprint) -> Option<Cursor>;       // None: INVALID_PAGE_TOKEN or INVALID_RESUME_TOKEN
pub fn page_size(page_size: i32) -> Result<usize, Status>;

// objects.rs
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Facts { pub kind: Kind, pub content_size: Option<u64>, pub level: Option<u8> }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expect { Commit, Tree, Symlink, File { size: u64 }, Chunk { parent_level: u8, last: bool, size: u64 } }
#[derive(Clone, Copy, Debug)] pub struct Edge { pub id: ObjectId, pub expect: Expect }
pub fn satisfies(expect: Expect, facts: &Facts) -> bool;           // 0127 decision 7; memory/objects.rs:129-260's checks
#[derive(Clone, Debug)]
pub struct Verified {
    pub id: ObjectId, pub encoding: Arc<[u8]>, pub facts: Facts,
    pub edges: Vec<Edge>,                 // references() without ROOT_COMMIT and EMPTY_TREE
    pub parent_count: u16, pub change_id: Option<[u8; 16]>,
}
pub fn verify(encoding: &[u8]) -> Result<Verified, reef_objects::FormatError>;   // ObjectId::of, then decode
pub struct ValidPart { pub id: ObjectId, pub size: u64, pub offset: u64, pub data: Vec<u8> }
pub struct ValidPut { pub repository: String, pub wholes: Vec<Verified>, pub parts: Vec<ValidPart> }
pub fn validate_put(request: v1::PutObjectsRequest) -> Result<ValidPut, Status>;  // memory/objects.rs:476-559
pub fn validate_check(request: &v1::CheckObjectsRequest) -> Result<Vec<ObjectId>, Status>;
pub struct Partial { pub size: u64, pub received: u64 }
pub enum PartStep { Probe { received: u64 }, Ignore { received: u64 }, Append { received: u64 }, Complete }
pub fn part_step(existing: Option<&Partial>, part: &ValidPart) -> Result<PartStep, Status>;  // apply_part's rules
pub fn completes_part(existing: Option<&Partial>, part: &ValidPart) -> bool; // part_step's Complete rule
pub fn verify_assembled(id: ObjectId, bytes: &[u8]) -> Result<Verified, Status>;   // OBJECT_INVALID with `id`
pub struct Known { pub facts: Facts, pub complete: bool }
pub fn batch_complete(new: &[Verified], known: &HashMap<ObjectId, Known>) -> Vec<bool>;  // children first
pub fn edge_ids(edges: &[Edge]) -> Vec<u8>;  pub fn parse_edge_ids(bytes: &[u8]) -> Vec<ObjectId>; // the `edges` column

// closure.rs: sans-IO. MemoryStore answers from its map; the server from SQL and the bucket, with no transaction open.
pub struct Node { pub facts: Facts, pub complete: bool, pub edges: Option<Vec<Edge>> } // edges: Some when !complete
pub struct ClosureWalk { /* frontier, visited, missing, invalid, budget */ }
pub struct WalkOutcome { pub missing: Vec<ObjectId>, pub invalid: Vec<ObjectId>,
                         pub newly_complete: Vec<ObjectId>, pub exhausted: bool, pub unanswered: bool }
impl ClosureWalk {
    pub fn new(roots: &[ObjectId], budget: Option<usize>) -> ClosureWalk;
    pub fn wants(&mut self) -> Option<Vec<ObjectId>>;               // the next round's ids; None: done
    pub fn feed(&mut self, id: ObjectId, node: Option<Node>);       // None: not stored
    pub fn finish(self) -> WalkOutcome;                             // clean: newly_complete is every visited incomplete object
}
/// Children-first order of a closure's unanchored part, for 0129 decision 6's batches.
/// PR 4 adds this, where anchoring lands (R4.02 PR 1 implements no anchoring).
pub struct AnchorWalk { /* stack, seen, post-order */ }
impl AnchorWalk {
    pub fn new(targets: &[ObjectId]) -> AnchorWalk;
    pub fn wants(&mut self) -> Option<Vec<ObjectId>>;               // ids whose (anchored, edges) it needs next
    pub fn feed(&mut self, id: ObjectId, anchored: bool, edges: &[ObjectId]);
    pub fn finish(self) -> Vec<ObjectId>;                           // post-order: every id after all of its children
}

// refs.rs: memory/refs.rs:146-411, in its order.
pub struct ValidUpdate { pub key: RefKey, pub expected: Option<ObjectId>, pub new: Option<ObjectId>, pub visibility: v1::Visibility }
pub struct ValidUpdates { pub repository: String, pub updates: Vec<ValidUpdate>, pub description: String, pub agent: String }
pub fn validate_update_refs(request: v1::UpdateRefsRequest) -> Result<ValidUpdates, Status>;
#[derive(Clone, Debug)]
pub struct RefRow { pub commit: ObjectId, pub visibility: v1::Visibility, pub owner_token_id: String,
                    pub owner_identity_id: String, pub updated_sequence: u64 }
pub enum Planned { AlreadyApplied, Plan(RefPlan) }                  // step 1: the answer has operation None
// RefPlan::apply leaves operation.id empty for the caller to chain with log::op_chain.
pub struct RefPlan { /* updates, current, holds */ }
pub struct CommitFacts { pub complete: bool, pub is_commit: bool, pub change_id: Option<[u8; 16]>,
                         pub walk: Option<WalkOutcome> }           // walk: phase 2's, for OBJECTS_MISSING's lists
impl RefPlan {
    pub fn new(updates: ValidUpdates, current: BTreeMap<RefKey, RefRow>) -> Result<Planned, Status>; // steps 1, 2
    pub fn new_commits(&self) -> Vec<ObjectId>;
    pub fn check_objects(self, facts: &BTreeMap<ObjectId, CommitFacts>) -> Result<RefPlan, Status>;  // steps 3, 4
    pub fn moved_bookmarks(&self) -> Vec<String>;
    pub fn apply(self, protected: &BTreeSet<String>, caller: &Caller, at: Recorded) -> Result<Applied, Status>; // 5, 6
}
pub struct Recorded { pub repo: RepoId, pub epoch: u64, pub sequence: u64, pub now_ms: i64 }
pub enum RefWrite { Upsert(RefKey, RefRow), Delete(RefKey) }
pub struct Applied { pub operation: v1::StoreOperation, pub writes: Vec<RefWrite>, pub targets: Vec<ObjectId> }

// fetch.rs: memory/fetch.rs:133-604 as sans-IO walkers.
pub struct ValidFetchObjects { pub repository: String, pub ids: Vec<ObjectId>, pub closure: v1::Closure,
                               pub prefixes: Vec<String>, pub haves: Vec<ObjectId>, pub resume: Option<u64>,
                               pub fingerprint: Fingerprint }     // repository is already the resolved 16-hex id
pub struct ValidFetchCommits { pub repository: String, pub wants: Vec<ObjectId>, pub haves: Vec<ObjectId>,
                               pub resume: Option<u64>, pub fingerprint: Fingerprint }
pub fn validate_fetch_objects(request: &v1::FetchObjectsRequest) -> Result<ValidFetchObjects, Status>;
pub fn validate_fetch_commits(request: &v1::FetchCommitsRequest) -> Result<ValidFetchCommits, Status>;
pub enum Emit { Object(ObjectId), Missing(ObjectId) }
pub struct TreeWalker { /* DFS stack, have trees by path */ }
impl TreeWalker {
    pub fn new(request: &ValidFetchObjects) -> TreeWalker;
    pub fn wants(&mut self) -> Vec<ObjectId>;                        // every id this round can name: a decoded tree's children, or a blocked id
    pub fn feed(&mut self, id: ObjectId, encoding: Option<&[u8]>);
    pub fn next(&mut self) -> Option<Emit>;                          // DFS pre-order, entries in tree order
}
pub struct CommitPlanner { /* rows fed and not passed, which side reached them, a queue by generation */ }
pub struct ReadAhead { /* rows a query away: read near the walk, held until fed */ }
impl CommitPlanner {
    pub fn new(request: &ValidFetchCommits) -> CommitPlanner;
    pub fn wants(&mut self) -> Option<Vec<ObjectId>>;                // no ids: call again
    pub fn feed(&mut self, id: ObjectId, commit: Option<(Vec<ObjectId>, Option<u64>)>); // parents, stored generation; None: not a stored commit
    pub fn feed_other(&mut self, id: ObjectId);                      // stored, not a commit (a parent id naming a blob or tree)
    pub fn finish(self) -> CommitPlan;                               // ordered by (generation, id)
}
pub struct CommitPlan { pub order: Vec<ObjectId>, pub missing: Vec<ObjectId>, pub unknown_haves: Vec<ObjectId> }
pub struct Frame { pub objects: Vec<Vec<u8>>, pub complete: Vec<bool>, pub parts: Vec<v1::ObjectPart>,
                   pub resume_next: usize, pub missing_ids: Vec<Vec<u8>>, pub unknown_have_ids: Vec<Vec<u8>> }
impl Frame { pub fn done_for(&self, len: usize) -> bool; }
pub struct ObjectFramer { /* budget, the frame_bytes knob */ }
impl ObjectFramer {
    pub fn new(frame_bytes: usize) -> ObjectFramer;
    pub fn start_at(&mut self, start: usize);                                 // resume cursor of the next push
    pub fn push(&mut self, id: ObjectId, encoding: Arc<[u8]>, complete: bool) -> Vec<Frame>; // whole objects, or one object's parts
    pub fn missing(&mut self, id: ObjectId);  pub fn finish(self) -> Vec<Frame>;
}

// log.rs
pub fn op_chain(previous: &[u8; 32], op_without_id: &v1::StoreOperation) -> [u8; 32];  // blake3(previous ‖ encoding); id = hex
pub const CHAIN_START: [u8; 32] = [0; 32];
pub fn op_matches(op: &v1::StoreOperation, change_ids: &[String], bookmarks: &[String]) -> bool;
pub fn op_weight(op: &v1::StoreOperation) -> usize;
pub struct Start { pub cursor: u64, pub epoch: u64 }
/// The checks before admission, in memory/log.rs:231-275's order; admission itself is the caller's.
pub fn subscribe_start(request: &v1::SubscribeStoreOperationsRequest, epoch: u64, head: u64) -> Result<Start, Status>;
pub fn check_live(subscribed_epoch: u64, read_epoch: u64, head: u64, cursor: u64) -> Result<(), Status>;  // read_epoch: read with the rows
pub struct LogFramer { /* filters, live, ops, bytes */ }
impl LogFramer {
    pub fn new(change_ids: Vec<String>, bookmarks: Vec<String>, live: bool) -> LogFramer;
    pub fn push(&mut self, op: Arc<v1::StoreOperation>) -> Option<v1::SubscribeStoreOperationsResponse>;
    pub fn flush(&mut self, head: u64, attestation_sequence: u64, epoch: u64) -> Option<v1::SubscribeStoreOperationsResponse>;
}

// attest.rs: memory/attest.rs:24-266.
pub struct CheckedWitness { pub key_id: String, pub envelope: Vec<u8>, pub public_key: Vec<u8> }
pub struct Checked { pub id: String, pub canonical: Vec<u8>, pub public_key: Vec<u8>, pub certificate: Vec<u8>,
                     pub issuer_public_key: Vec<u8>, pub witnesses: Vec<CheckedWitness>,
                     pub subject_key: String, pub subject_hex: String, pub predicate_type: String }
pub fn validate_put(request: &v1::PutAttestationsRequest, root: &TrustedRoot) -> Result<Vec<Checked>, Status>;
pub struct Existing { pub key_ids: Vec<String>, pub change_ids: Vec<String>, // stored order
                      pub certificate: Vec<u8>, pub issuer_public_key: Vec<u8> }
pub struct Merge { pub witnesses: Vec<CheckedWitness>, pub change_ids: Vec<String>, pub takes_certificate: bool,
                   pub new_sequence: bool }
pub fn merge(index: usize, existing: Option<&Existing>, checked: &Checked, change_ids: &[String]) -> Result<Merge, Status>;
pub fn att_chain(previous: &[u8; 32], attestation_id: &str, witnesses: &[CheckedWitness], certificate: &[u8],
                 issuer_public_key: &[u8], change_ids: &[String]) -> [u8; 32];
pub fn response_witnesses(stored: &[CheckedWitness], preferred: &[String]) -> Vec<v1::Witness>; // preferred, then earliest
pub fn page_weight(stored: &v1::StoredAttestation) -> usize;                // ListAttestations' 3 MiB page measure
pub struct ListFilter { pub limit: usize }
pub fn validate_list(request: &v1::ListAttestationsRequest) -> Result<ListFilter, Status>;

// grpc.rs
pub struct NotImplementedLayer;    // a bare UNIMPLEMENTED on a declared reef.api.v1 path gains reason NOT_IMPLEMENTED
```

### `reef-store`

```
crates/reef-store/
  Cargo.toml                       testing = []; dev-dependencies (path only): reef-store (testing), reef-store-testing
  src/main.rs                      clap: serve, migrate, init, token, key, retention, quota, restore-finish, repo-reset, blocks, sweep-unknown, bucket audit, pin, health
  src/lib.rs                       Server, ServerHandle, Seams, StartError
  src/config.rs                    Config and its sections; KEYS
  src/clock.rs                     Clock, SystemClock, boot_now (suspend-counting)
  src/telemetry.rs                 fields
  src/metrics.rs                   Metrics (one prometheus-client Registry), MetricsLayer
  src/ops.rs                       the ops listener: /healthz, /readyz, /metrics; the loopback rule
  src/tls.rs                       ServerTls: files or the sealed generated identity
  src/proxy.rs                     PROXY protocol v2 parser (trusted_proxies)
  src/listener.rs                  accept loop, connection caps, handshakes, the 30 s unauthenticated close, PeerGuardLayer
  src/limits.rs                    LimitsLayer: TokenLimits, RepoLimits, SubscriptionShares
  src/streams.rs                   StreamRegistry: open streams by token, for revocation
  src/auth.rs                      TokenAuthenticator, TokenCache
  src/keys.rs                      Keks, seal and open, KeyCache, Signer
  src/store.rs                     Store: the internal API handlers and later followers call
  src/store/{objects,parts,reader,write}.rs   uploads, partial uploads, ObjectReader, the owner's write transaction
  src/segment.rs                   SegmentId, segment_key
  src/anchor.rs                    Anchorer: bottom-up batches (0129 decision 6)
  src/ledger.rs                    Ledger: the conditional ensure, coalescing, blocks, the tidy (decision 8, G1)
  src/owner.rs                     Ownership: the fence record, the heartbeat, owner-valid, restore_finish, epoch::raise, bucket_audit (G2, G3)
  src/service/{repository,objects,refs,log,attestations}.rs   tonic impls over Store
  src/subscribe/{feed,reader}.rs   LogFeed (LISTEN, polls, the broker's producer), the reader task
  src/gc.rs                        Collector, the scheduler, Mark, the batches, the owner-only passes
  src/bucket/{mod,s3,sigv4}.rs     Bucket, Key, S3Bucket, SigV4
  src/bucket/client.rs             Client: timeout, retries, the in-flight bound, metrics, put_own, the start-up probes
  src/bucket/{fs,fault}.rs         FsBucket, FaultBucket (feature `testing`)
  src/db/{mod,pgtls,migrate,meta,repos,objects,usage,refs,log,ledger,attest,tokens,keys,gc}.rs
  src/db/migrations/0001_store.sql
  src/testing.rs                   ManualClock, Knobs, Hooks (feature `testing`; names no crate)
  tests/support/{mod,control}.rs   TestServices, TestStore, ControlBridge (impl Control)
  tests/{bucket,owner,cli,repository,listener,objects,refs,ledger,subscribe,attest,gc,continuity,differential,conformance,image,ops,shutdown}.rs
```

```rust
// lib.rs
pub struct Seams {
    pub clock: Arc<dyn Clock>,
    pub authenticator: Option<Arc<dyn Authenticator>>,   // None: TokenAuthenticator over the tokens table
    pub authorizer: Arc<dyn Authorizer>,                  // ScopeAuthorizer until R4.09
    pub bucket: Option<Arc<dyn Bucket>>,                  // None: S3Bucket from the config; tests pass FsBucket or FaultBucket
    #[cfg(feature = "testing")] pub knobs: Arc<testing::Knobs>,
}
pub struct Server;
impl Server { pub async fn start(config: Config, seams: Seams) -> Result<ServerHandle, StartError>; }
pub struct ServerHandle { /* join handles, CancellationToken */ }
impl ServerHandle {
    pub fn api_addr(&self) -> SocketAddr;  pub fn ops_addr(&self) -> SocketAddr;  pub fn pin(&self) -> &str;
    pub fn store(&self) -> &Store;          pub async fn shutdown(self);
}
#[derive(Debug, thiserror::Error)]
pub enum StartError { Config(String), MissingKek(PathBuf), OtherStore { found: String }, NoConditionalWrites, Tls(String),   // exit 2 (no fallback mode)
                      DatabaseTooNew { found: u32, known: u32 }, MigrationEdited(u32),
                      Database(String), Bucket(String), Bind(String) }                                // exit 1

// clock.rs
pub trait Clock: Send + Sync + 'static {
    fn now_ms(&self) -> i64;
    fn boot_now(&self) -> Duration;                       // the fence's durations; ManualClock moves it
}
pub struct SystemClock;
/// Suspend-counting monotonic time (0129 decision 8): `CLOCK_BOOTTIME` on Linux, `CLOCK_MONOTONIC` on macOS,
/// through `nix`. Never `std::time::Instant`, which does not count suspend on Linux.
pub fn boot_now() -> Duration;
// PR 2b, with ManualClock: Clock::changed() and sleep_until(clock, at_ms).

// store.rs: the only path from a handler to state. It owns nothing itself.
pub struct Store { inner: Arc<Inner> }
struct Inner { db: Metadata, bucket: Arc<dyn Bucket>, ledger: Ledger, owner: Ownership,
               broker: Arc<Broker<RepoId, u64, OpItem>>, heads: Arc<Heads>, keys: Arc<KeyCache>, streams: Arc<StreamRegistry>,
               clock: Arc<dyn Clock>, authorizer: Arc<dyn Authorizer>, limits: Limits, metrics: Metrics,
               trusted_root: Arc<TrustedRoot> }
impl Store {
    pub async fn store_info(&self) -> Result<v1::GetStoreInfoResponse, Status>;
    pub async fn create_repository(&self, caller: &Caller, r: v1::CreateRepositoryRequest) -> Result<v1::CreateRepositoryResponse, Status>;
    // check_objects and put_objects are `Replica`'s, the Store's insides: they take the `Granted`
    // repository that only the authorizer's gate makes.
    pub fn fetch_objects(&self, caller: &Caller, r: v1::FetchObjectsRequest) -> BoxStream<'static, Result<v1::FetchObjectsResponse, Status>>;
    pub fn fetch_commits(&self, caller: &Caller, r: v1::FetchCommitsRequest) -> BoxStream<'static, Result<v1::FetchCommitsResponse, Status>>;
    pub async fn update_refs(&self, caller: &Caller, r: v1::UpdateRefsRequest) -> Result<v1::UpdateRefsResponse, Status>;
    pub async fn subscribe(&self, caller: &Caller, conn: ConnId, r: v1::SubscribeStoreOperationsRequest)
        -> Result<BoxStream<'static, Result<v1::SubscribeStoreOperationsResponse, Status>>, Status>;
    pub async fn put_attestations(&self, caller: &Caller, r: v1::PutAttestationsRequest) -> Result<v1::PutAttestationsResponse, Status>;
    // and get_repository, list_refs, list_store_operations, list_attestations
}
pub struct ObjectReader { /* pool, bucket, prefix */ }   // verified reads by id, with no lease and no server, for R4.11's ObjectSource
impl ObjectReader { pub async fn read(&self, repo: RepoId, ids: &[ObjectId]) -> Result<Vec<(ObjectId, Option<Arc<[u8]>>)>, ReadError>; }
pub fn segment_key(prefix: &str, repo: RepoId, segment: SegmentId) -> Result<Key, BucketError>;   // all a `segments` row names
pub struct OpItem { pub epoch: u64, pub op: Arc<v1::StoreOperation>, pub weight: usize }   // impl reef_broker::Item

// db/mod.rs: owns every SQL statement. Multi-row statements take their ids sorted.
pub struct Metadata { pool: deadpool_postgres::Pool, config: DatabaseConfig }
pub struct Tx<'a> { /* deadpool Transaction, and the repository it fenced */ }
pub enum Fence { Shared, Exclusive { lock_timeout: Duration } }
impl Metadata {
    pub async fn connect(config: &DatabaseConfig) -> Result<Metadata, DbError>;  // session timeouts, synchronous_commit = on
    pub async fn migrate(&self) -> Result<u32, MigrateError>;
    pub async fn fenced(&self, repo: RepoId, fence: Fence) -> Result<Tx<'_>, Status>;  // BEGIN; the fence
    pub async fn snapshot_read(&self) -> Result<Tx<'_>, Status>;  // BEGIN REPEATABLE READ, READ ONLY: the collector's mark
    pub async fn session(&self) -> Result<tokio_postgres::Client, DbError>;  // a dedicated session: the feed's LISTEN, the check's lock 3
}
pub const MIGRATIONS: &[(&str, &str)] = &[("0001_store", include_str!("migrations/0001_store.sql"))];
pub const MIGRATION_DIGESTS: &[&str] = &["<blake3 hex>"];
pub fn status_of(e: &tokio_postgres::Error) -> Status;   // 40P01, 40001, 55P03: UNAVAILABLE retry_after_ms 100
// db/meta.rs
/// A call's first statement: the block, the owner generation, the epoch, and the repository's heads, chains and ledger marks.
pub struct Snapshot { pub blocked: bool, pub owner_generation: u64, pub repo_epoch: u64,
                      pub head: (u64, [u8; 32]), pub attestation_head: (u64, [u8; 32]),
                      pub marks: (ledger::Mark, ledger::Mark), pub chains_at_marks: (Option<[u8; 32]>, Option<[u8; 32]>) }
pub async fn snapshot(conn: &impl GenericClient, repo: RepoId) -> Result<Snapshot, Status>;
// db/log.rs
pub struct Locked { pub head: u64, pub chain: [u8; 32], pub owner_generation: u64 }
pub async fn lock_log(tx: &Tx<'_>, repo: RepoId) -> Result<Locked, Status>;          // FOR UPDATE; head, chain, generation
pub async fn append(tx: &Tx<'_>, repo: RepoId, locked: &Locked, ops: Vec<v1::StoreOperation>) -> Result<(u64, [u8; 32]), Status>; // chained rows and head; no NOTIFY
// db/objects.rs
pub struct Extended { pub id: ObjectId, pub complete: bool, pub resurrected: bool }
pub async fn extend(tx: &Tx<'_>, repo: RepoId, ids: &[ObjectId], until_ms: i64, now_ms: i64, margin_ms: i64)
    -> Result<Vec<Extended>, Status>;                     // the WITH prev … FOR UPDATE CTE; writes gc_resurrected rows
pub async fn insert_pending_segment(conn: &impl GenericClient, repo: RepoId, segment: [u8; 16], bytes: u64, now_ms: i64) -> Result<(), Status>;
// db/usage.rs: exact, in the write path; 16 stripes.
pub struct Usage { pub unanchored_bytes: i64, pub unanchored_objects: i64, pub unanchored_edge_bytes: i64, pub partial_bytes: i64 }
pub fn stripe(token_id: &str) -> i16;                     // blake3(token_id)[0] % 16
pub async fn add(tx: &Tx<'_>, repo: RepoId, stripe: i16, delta: &Usage) -> Result<(), Status>;
pub async fn total(conn: &impl GenericClient, repo: RepoId) -> Result<Usage, Status>;

// bucket/mod.rs: owns every bucket request; five operations.
pub struct Key(String);
impl Key {
    pub fn new(key: impl Into<String>) -> Option<Key>;  // None for one that could name the bucket itself
    pub fn as_str(&self) -> &str;
    // The layout's constructors come with the parts that write each kind of key:
    pub fn segment(prefix: &str, repo: RepoId, segment: [u8; 16]) -> Key;
    pub fn ledger(prefix: &str, repo: RepoId, kind: LedgerKind, epoch: u64, sequence: u64) -> Key; // l/{repo}/{log|att}/{epoch:016x}/{seq:016x}
    pub fn ledger_prefix(prefix: &str, repo: RepoId) -> String;
    pub fn epoch_marker(prefix: &str) -> Key;  pub fn owner(prefix: &str) -> Key; // meta/*
    pub fn repositories(prefix: &str) -> String;                                       // r/, listed with delimiter '/'
}
#[async_trait::async_trait]
pub trait Bucket: Send + Sync + 'static {
    async fn put(&self, key: &Key, bytes: Bytes, condition: Condition) -> Result<Put, BucketError>;  // Put::Created { etag } or Put::PreconditionFailed
    async fn get(&self, key: &Key, range: Option<Range<u64>>) -> Result<Option<(Bytes, String)>, BucketError>; // None: no such key; with its ETag
    async fn head(&self, key: &Key) -> Result<Option<u64>, BucketError>;
    async fn delete(&self, key: &Key) -> Result<(), BucketError>;           // a missing key is Ok
    async fn list(&self, request: &List<'_>) -> Result<ListPage, BucketError>;
}
pub enum Condition { None, IfNoneMatch, IfMatch(String) }
pub enum Put { Created { etag: String }, PreconditionFailed }
pub struct List<'a> { pub prefix: &'a str, pub delimiter: Option<char>, pub start_after: Option<&'a str>,
                      pub max_keys: u16, pub continuation: Option<&'a str> }
pub struct ListPage { pub keys: Vec<(String, SystemTime)>, pub prefixes: Vec<String>, pub next: Option<String> }
// bucket/client.rs: every request of the store's goes through it.
pub struct Client { /* bucket: Arc<dyn Bucket>, in_flight: Semaphore (64), metrics: BucketMetrics */ }
impl Client {
    pub fn new(bucket: Arc<dyn Bucket>, metrics: BucketMetrics) -> Client;
    // put, get, head, delete, list: as Bucket's, with 10 s an attempt and retries after 100 ms and 400 ms.
    /// A conditional PUT whose 412 or error is followed by a GET that `is_mine` judges. After a 412,
    /// no key: write again. After an error, a GET that settles nothing returns that error.
    pub async fn put_own(&self, key: &Key, bytes: Bytes, condition: Condition,
                         is_mine: impl Fn(&[u8]) -> bool + Send) -> Result<Owned, BucketError>;
    pub async fn probe_conditional_writes(&self, prefix: &str) -> Result<(), ProbeError>;  // {prefix}meta/probe/<random>
    pub async fn probe_listing(&self, prefix: &str) -> Result<(), ProbeError>;             // read-after-write LIST
}
pub enum Owned { Landed { etag: String }, Lost { body: Bytes, etag: String } }
pub struct BucketMetrics;  impl BucketMetrics { pub fn register(registry: &mut Registry) -> BucketMetrics; }
// bucket/sigv4.rs, private
fn sign<T>(request: &mut http::Request<T>, payload_sha256: &str, creds: &Credentials, region: &str, service: &str,
           at: SystemTime) -> Result<(), String>;
// bucket/fault.rs (testing): fault injection over any Bucket (from candidate B).
pub enum FailPoint { Put, PutAfter, Get, Delete, DeleteAfter, List, ListStale, Stall(Duration), NoConditional } // *After: the write lands, then the call errs; NoConditional stays, the rest fire once
pub enum KeyMatch { Any, Segments, LargerThan(u64), Ledger, Meta }
pub struct FaultBucket { /* inner: Arc<dyn Bucket>, plan: Mutex<VecDeque<(KeyMatch, FailPoint)>> */ }
impl FaultBucket {
    pub fn new(inner: Arc<dyn Bucket>) -> FaultBucket;
    pub fn fail(&self, keys: KeyMatch, at: FailPoint);                 // the next matching request
}

// ledger.rs: 0129 decision 8 (G1).
#[derive(Clone, Copy, PartialEq, Eq, Hash)] pub enum LedgerKind { Log, Attestations }
pub struct Ledger { /* bucket, db, inflight: Mutex<HashMap<(RepoId, LedgerKind, u64), Shared<BoxFuture<'static, Result<(), Status>>>>> */ }  // per position
/// ledger_heads' mark for one kind: the position and the chain it had when keyed.
pub struct Mark { pub sequence: u64, pub chain: Option<[u8; 32]> }
impl Ledger {
    /// Makes sure every position in (mark, sequence] is keyed with its chain, ascending, none skipped (0129 decision 8).
    /// Fast path only when `mark` covers `sequence` and `chain_at_mark` (read from the database now) equals `mark.chain`.
    /// Otherwise reads the chains of the range, and for each position joins an in-flight PUT or issues a create with
    /// If-None-Match: * (up to 16 in flight); a 412 is followed by a GET, and its own chain is success. Stops at the
    /// first conflict. Non-owners never create; they only GET.
    pub async fn ensure(&self, repo: RepoId, kind: LedgerKind, epoch: u64, sequence: u64,
                        mark: &Mark, chain_at_mark: Option<[u8; 32]>, owner_valid: bool) -> Result<Shown, Status>;
    pub async fn tidy(&self, repo: RepoId, older_than: SystemTime) -> Result<u64, Status>;  // owner only
}
pub enum Shown { Ok, Conflict { sequence: u64, existing: [u8; 32] }, NotKeyed }   // Conflict blocks the repository; NotKeyed: a non-owner refuses
pub async fn block(db: &Metadata, repo: RepoId, kind: LedgerKind, epoch: u64, sequence: u64, now_ms: i64) -> Result<(), Status>;

// owner.rs: 0129 decision 8 (G2, G3).
#[derive(Clone, Serialize, Deserialize)]
pub struct OwnerRecord { pub store_id: [u8; 16], pub owner_id: [u8; 16], pub generation: u64, pub write_id: [u8; 16],
                         pub identity: DbIdentity, pub heartbeat_ms: i64 }
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbIdentity { pub system_identifier: u64, pub database_oid: u32, pub instance: String }  // pg_control_system(), the oid, ownership.instance
pub struct Marker { pub epoch: u64, pub write_id: [u8; 16] }                                    // meta/epoch
pub struct Ownership { /* db, bucket, identity: DbIdentity, last_seen: Mutex<Option<(u64, Duration)>> (generation, boot_now() when it last advanced) */ }
impl Ownership {
    pub async fn init(&self, store_id: [u8; 16], owner_id: [u8; 16]) -> Result<(), StartError>;  // If-None-Match: *
    pub async fn check_store(&self, db_store_id: [u8; 16]) -> Result<(), StartError>;         // OtherStore, at serve's start
    /// The heartbeat, run by the holder of lock 3 at start and every 10 s: read with ETag; the record must name this
    /// database (identity, owner_id, generation or generation + 1 with the pending write_id); pending; If-Match PUT;
    /// on 412 a GET that recognizes its own write_id; commit.
    pub async fn advance(&self) -> Result<Advance, Status>;
    pub fn observe(&self, db_generation: u64);           // every feed poll and every write's locked statement
    pub fn owner_valid(&self) -> Option<u64>;            // the generation, if it advanced within 30 s of boot_now()
    pub fn owner_valid_for(&self, at_least: Duration) -> bool;  // before each bucket batch: 10 s to spare
}
pub enum Advance { Advanced(u64), NotOwner, Retry }
/// restore-finish: takeover naming the current owner_id (with the 60 s watch unless forced), then either the
/// compare-and-raise or, with same_history, the check that this database extends every shown position.
/// On the owning database it is the raise and the clearing only; the Control restore hook calls that.
pub async fn restore_finish(store: &Store, takeover: Takeover, same_history: bool, at_least: u64) -> Result<u64, RestoreError>;
pub enum Takeover { No, Wait { owner_id: [u8; 16] }, Force { owner_id: [u8; 16] } }
pub enum RestoreError { NotOwner { record: OwnerRecord }, WrongOwnerId { record: OwnerRecord },
                        LiveOwner { record: OwnerRecord }, HistoryDiffers { repo: RepoId, kind: LedgerKind, sequence: u64 },
                        Store(Status) }
pub async fn repo_reset(store: &Store, repo: RepoId) -> Result<u64, Status>;   // marker first, then the repository's epoch; clears its block
pub async fn quota_set(store: &Store, repo: RepoId, quota: QuotaOverride) -> Result<(), Status>;  // refuses above gc.mark_memory_limit
pub async fn blocks(store: &Store) -> Result<Vec<Blocked>, Status>;
/// Moves unnamed r/*/s/ keys modified at or after `after` to trash/{date}/; never l/ or a/. Owner only.
pub async fn sweep_unknown(store: &Store, after: SystemTime, owner_id: [u8; 16]) -> Result<u64, Status>;
pub mod epoch {
    /// n = max(floor, marker, every repository's epoch, at_least - 1) + 1; the marker by If-Match with its write_id,
    /// then UPDATE … WHERE epoch = $observed and every repository to at least n.
    pub async fn raise(db: &Metadata, bucket: &dyn Bucket, observed: u64, at_least: u64) -> Result<u64, Status>;
}
pub async fn bucket_audit(store: &Store) -> Result<AuditReport, Status>;   // counts; deletes nothing

// anchor.rs: 0129 decision 6.
pub struct Anchorer { /* db, batch: 1000 */ }
impl Anchorer {
    pub async fn anchor(&self, repo: RepoId, stripe: i16, targets: &[ObjectId]) -> Result<u64, Status>;  // children first; subtracts usage
    pub async fn anchor_in(&self, tx: &Tx<'_>, repo: RepoId, stripe: i16, targets: &[ObjectId], limit: usize) -> Result<Option<u64>, Status>; // None: over limit
}

// keys.rs
pub struct Keks { keys: Vec<([u8; 32], String)> }     // the first is current; matched by kek_id; zeroized on drop
impl Keks { pub fn load(paths: &[PathBuf]) -> io::Result<Keks>; pub fn current_id(&self) -> &str;
            pub fn seal(&self, aad: &[u8], plain: &[u8]) -> (Vec<u8>, String);
            pub fn open(&self, kek_id: &str, aad: &[u8], sealed: &[u8]) -> Result<Vec<u8>, KeyError>; }
pub struct Signer { key: reef_evidence::SigningKey, key_id: String }
impl Signer {
    pub fn public_spki(&self) -> &[u8];  pub fn key_id(&self) -> &str;
    pub fn sign_witness(&self, attestation_id: &str, at_ms: i64) -> Result<v1::Witness, KeyError>; // WitnessKind::ReefStore (R4.12)
    pub fn sign_receipt(&self, payload_type: &str, payload: &[u8]) -> reef_evidence::Envelope;   // R4.11's predicate
}
pub struct KeyCache { current: RwLock<Arc<Signer>> }   // reloaded on a `key` notice and on every poll

// auth.rs
pub struct TokenCache { tokens: RwLock<Arc<HashMap<String, TokenRow>>> }   // reloaded on a `tokens` notice and every 30 s
pub struct TokenAuthenticator { cache: Arc<TokenCache>, clock: Arc<dyn Clock>, dummy: blake3::Hash }
impl Authenticator for TokenAuthenticator { fn authenticate(&self, bearer: &str) -> Result<Caller, AuthError>; }
// state is judged only after the blake3::Hash comparison matches

// streams.rs
pub struct StreamRegistry { /* token_id -> Vec<(ConnId, CancellationToken)> */ }
impl StreamRegistry {
    pub fn register(&self, token_id: &str, conn: ConnId) -> StreamGuard;
    pub fn end_token(&self, token_id: &str, state: TokenState);  // PERMISSION_DENIED, STORE_TOKEN_INVALID
}

// limits.rs
pub struct Limits { pub tokens: TokenLimits, pub repos: RepoLimits, pub subscriptions: SubscriptionShares, /* pool, bucket, assembly */ }
pub struct TokenLimits { /* per token id: 32 unary, 16 fetch streams */ }
pub struct RepoLimits  { /* per repository: 32 write calls, 64 fetch streams */ }
pub struct SubscriptionShares { per_connection: usize, per_token: usize, limit: usize, /* counts */ }
impl SubscriptionShares {
    /// In order: the connection's, the token's, the replica's; Err(too_many_subscriptions(bound)).
    pub fn admit(&self, conn: ConnId, token_id: &str) -> Result<SlotGuard, Status>;
}
#[derive(Clone, Copy, PartialEq, Eq, Hash)] pub struct ConnId(u64);   // from the listener's Connected::ConnectInfo

// proxy.rs
pub fn parse_v2(header: &[u8]) -> Result<Option<(SocketAddr, usize)>, ProxyError>;   // the client address and the header length

// subscribe/feed.rs
pub struct Heads { pub epoch: watch::Sender<u64>, pub attestations: Mutex<HashMap<RepoId, watch::Sender<u64>>> }
pub struct LogFeed;   // one task per replica
impl LogFeed { pub async fn run(store: Store, poll: Duration, shutdown: CancellationToken); }
// each poll: heads with the epoch, owner_generation (Ownership::observe); key reload

// gc.rs: 0129 decision 10.
pub struct Collector { store: Store, config: GcConfig }
pub struct StagingTotals { pub objects: i64, pub bytes: i64, pub edge_bytes: i64 }   // expired staging_pushes rows only: what the quota counts
pub struct Mark { pub t0_ms: i64, pub resurrections_read_to: Option<i64>, pub consumed: Vec<i64>, // set only under the fence
                  pub doomed: Vec<ObjectId>,                                                     // parents before children
                  pub edges: HashMap<ObjectId, Vec<ObjectId>> }                         // D's own edges, for sparing
impl Collector {
    pub async fn run(self, shutdown: CancellationToken);                                  // the scheduler loop; only while owner-valid
    pub async fn mark(&self, repo: RepoId, now_ms: i64) -> Result<Mark, Status>;          // REPEATABLE READ, cursor, no fence
    pub async fn delete(&self, repo: RepoId, mark: &mut Mark) -> Result<DeleteReport, Status>; // batches; spares resurrected closures
    pub async fn sweep_bytes(&self, repo: RepoId, now_ms: i64) -> Result<u64, Status>;    // owner only: key, then row
    pub async fn sweep_pending(&self, repo: RepoId, now_ms: i64) -> Result<u64, Status>;  // owner only: pending rows over an hour
    pub async fn sweep_trash(&self, now_ms: i64) -> Result<u64, Status>;                 // owner only: trash older than gc.trash_retention
    pub async fn expire_staging(&self, repo: RepoId, now_ms: i64) -> Result<u64, Status>;  // owner only: reef/push/* idle past gc.staging_expiry
    pub fn mark_fits(usage: &Usage, limit: u64) -> bool;   // the unanchored counters only (what the mark holds): 100 B/object + edge bytes <= limit
}
pub enum DeleteReport { Done { deleted: u64, spared: u64 }, Yielded { deleted: u64, why: Yield } }
pub enum Yield { FenceBusy, MarkTimeout, Shutdown }

// testing.rs (feature `testing`): no dependency on reef-store-testing.
pub struct Knobs { pub frame_bytes: AtomicUsize, pub cut_after: AtomicUsize, pub keepalive: watch::Sender<u64>,
                   pub pause_after_batch: Mutex<Option<oneshot::Sender<()>>>,
                   pub pause_before_commit: Mutex<Option<oneshot::Sender<()>>> }   // UpdateRefs between phases 3 and 4
pub struct ManualClock { offset_ms: AtomicI64, changed: watch::Sender<u64> }
impl ManualClock { pub fn advance(&self, by: Duration); }
pub struct Hooks { store: Store, clock: Arc<ManualClock>, knobs: Arc<Knobs> }
impl Hooks {
    pub async fn snapshot(&self) -> Result<u32, Status>;                 // schema reef_snap_<n>
    pub async fn restore(&self, snapshot: u32) -> Result<u64, Status>;   // rows back, then restore_finish: the new epoch
    pub async fn restore_rows_only(&self, snapshot: u32) -> Result<(), Status>;  // continuity tests: no raise
    pub async fn seed_operations(&self, repo: &str, count: u32) -> Result<(), Status>;  // db::log::append, then the ledger
    pub async fn protect_bookmark(&self, repo: &str, bookmark: &str) -> Result<(), Status>;
    pub async fn collect(&self) -> Result<(), Status>;                   // every repository, at the clock
    pub fn set_frame_bytes(&self, bytes: Option<usize>);  pub fn cut_after(&self, frames: Option<u32>);
    pub fn keepalive_now(&self);  pub fn advance_clock(&self, by: Duration);  pub fn now_ms(&self) -> i64;
}

// tests/support/mod.rs and control.rs (test code, not in the published crate)
pub struct TestServices { pub database_url: String, pub s3_endpoint: String, pub bucket: String,
                          pub access_key: String, pub secret_key: String,
                          pub pg_container: Option<String>, pub backup_url: Option<String>, pub continuity: bool }
impl TestServices { pub fn from_env() -> Option<TestServices>; }   // None: print `skipped:`; panic when required
pub struct TestStore { pub handle: ServerHandle, pub hooks: Arc<Hooks>, pub tokens: Tokens, /* database, role, prefix, kek dir */ }
impl TestStore {
    pub async fn start(services: &TestServices, tune: impl FnOnce(&mut Config)) -> TestStore; // default limits, pool 8, window 24 h
    pub fn endpoint(&self) -> Endpoint;                                // with_control(ControlBridge)
    pub async fn replica(&self, tune: impl FnOnce(&mut Config)) -> ServerHandle;  // a second Server on the same database and prefix
}
pub struct ControlBridge { hooks: Arc<Hooks> }
impl reef_store_testing::conformance::Control for ControlBridge { /* every hook through Hooks, in block_in_place */ }
```

### Who owns each piece of state

| State | Owner (only writer) | Readers |
| --- | --- | --- |
| `repositories` (and their epochs, quota overrides and blocks), `log_heads` (and chain), `operations`, `refs` | `db::repos`, `db::log`, `db::refs`, under the log lock; blocks by `ledger::block` and `restore_finish` | handlers, the feed |
| `ledger_heads`, the bucket's `l/` keys | `Ledger::ensure` (owner creates; non-owners only GET); `Ledger::tidy` (owner only) | every path that shows a position |
| `objects`, `segments`, `partial_*` | `db::objects` under the shared fence; `gc` under the exclusive fence, one batch at a time | handlers, the `ClosureWalk` and `AnchorWalk` drivers, the mark |
| `objects.anchored` | `Anchorer`, bottom-up, under the shared fence | the mark, the `DELETE`'s guard |
| `repo_usage` | `db::usage::add` in the same transactions as inserts, anchoring, parts and deletions | the quota check, the mark's bound |
| `staging_pushes` | `Anchorer` (steps of a `reef/push/*` target, and deletion when a real bookmark's walk meets a row's tip), `UpdateRefs` (the client's deletion), `gc::expire_staging`, `staging forget` | the quota check (expired rows only) |
| `gc_resurrected` | writers that touch a collectable object; `gc` deletes what it read | the collector's batches |
| `gc_state` lease and times | `gc` | `gc`; `PutObjects` (the quota's retry time) |
| `attestations`, `attestation_*`, `attestation_heads` | `db::attest` under the attestation lock | handlers |
| `store_meta.epoch`, the bucket's `meta/epoch` | `epoch::raise` (restore-finish, the restore hook), owner only | every response, the feed |
| `store_meta.store_id`, `owner_id`, `owner_generation`, `owner_pending_generation`; the bucket's `meta/owner` | `init`; `Ownership::advance` (lock 3's holder); `restore_finish` | every write, every deleting pass, readiness |
| `store_meta.retention_*` | `reef-store retention set` | `retained_until`, `gc` |
| `tokens`, `signing_keys`, `tls_identity` | the CLI and first start | `TokenCache`, `KeyCache`, `ServerTls` |
| broker rings | `LogFeed` (the producer) | readers |
| subscription shares, the stream registry, semaphores, when the generation last advanced | the replica's `Limits`, `StreamRegistry` and `Ownership` | admission, revocation, every write |
