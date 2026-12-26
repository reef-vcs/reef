# Sketch: R4.01 store protocol and R4.03 Reef object backend

The Rust crates, modules and signatures of [ADR 0127](../../adr/0127-store-protocol.md) and [ADR 0128](../../adr/0128-reef-object-backend.md), which the [R4.01](R4.01-store-protocol.md) and [R4.03](R4.03-reef-object-backend.md) briefs build on. Signatures are the contract; bodies are not shown. "0127" and "0128" are those ADRs. The order of pull requests and each one's tests are in the [README](README.md#the-order-the-foundation-lands-in) and the briefs, not here; where a brief and this sketch disagree, the brief wins and this file is fixed in the same PR.

## Crates

| Crate | New | Holds | May depend on | Must not link |
| --- | --- | --- | --- | --- |
| `reef-objects` | yes | The object format: encode, decode, hash, the chunker, git-id recomputation (moved from `reef-executor/src/githash.rs`) | `blake3`, `sha1dc` and `sha2` (feature `git`), `reef-error` | jj-lib, tokio, tonic, prost, rusqlite |
| `reef-pack` | yes | The local cache: packs and their locks, the SQLite index, `file_sizes`, GC, compaction, `git_map` and `git_claims` | `reef-objects`, `rusqlite`, `zstd` | jj-lib, tokio, tonic |
| `reef-api` | no | Gains `proto/reef/store/v1/*.proto`, `reef_api::store::v1`, `STORE_REVISION`, `STORE_DIGESTS`, `store_access`, `store_methods`, `STORE_FILE_DESCRIPTOR_SET`, and `reef_api::store::auth` (the server-side seam); `build.rs` gains `STORE_V1` beside `V1`, with tables of its own (`access`, `methods()` and `FILE_DESCRIPTOR_SET` stay v1 only) | as today | as today |
| `reef-sync` | yes | The store client: transport, credentials, push and fetch plans over objects, large-object parts, the epoch check, `StoreSource` | `reef-api`, `reef-client` (for `client_config`, made `pub`), `reef-objects`, `reef-pack`, `reef-evidence`, `tokio`, `tonic`, `rustls` | jj-lib |
| `reef-lib` | no | `jj::reef_backend` (the `Backend` impl), `jj::store_factories`, `jj::migrate`, `jj::remote_view` | adds `reef-objects`, `reef-pack` | tonic (unchanged rule) |
| `reef-daemon` | no | `sync/` (per-repository follower, clone, push, the `SourceResolver`), `evidence/witness.rs`, migration service, `db/idcolumns.rs`, DB migration `0056` | adds `reef-sync` | |
| `reef-evidence` | no | `TreeDigest::Reef`, `CommitDigest::Reef`, `witness` | unchanged | unchanged |
| `reef-executor` | no | Verifies a Reef tree with `reef-objects`; its git hashing is `reef_objects::git` | adds `reef-objects` | |
| `reef-store-testing` | yes, `publish = false` | `MemoryStore` (every `reef.store.v1` RPC in memory, over TLS on loopback) and `conformance` (`run`, `Report`, `Control`) | `reef-api`, `reef-objects`, `reef-evidence`, `tokio`, `tonic`, `rustls`, `rcgen` | jj-lib, `reef-lib`, `reef-daemon` |
| `reef-testing` | no | unchanged: it depends on no Reef crate ([0007](../../adr/0007-crate-layout.md); `crate_graph`'s `reef_testing_has_no_non_dev_reef_dependency`) | | every Reef crate |

`reef-sync` has no jj-lib so R4.02's server can use it as the client of an upstream store (R4.12). The server's auth seam is in `reef-api`, so a server that is not a client takes neither `reef-pack`, `rusqlite` nor `zstd` for two traits. `reef_lib::jj` stays the only place that names jj-lib types ([0008](../../adr/0008-jj-lib-embedding-findings.md)). The `crate_graph` test gains the "must not link" column, each new crate in `MEMBERS`, and the new edges of `reef-lib` and `reef-executor`.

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
pub struct Entry<'a> { pub name: &'a str, pub value: EntryValue<'a>, pub git_mode: Option<u32> }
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
    pub fn mark_on_store(&self, ids: &[ObjectId]) -> Result<(), CacheError>;
    pub fn clear_on_store(&self) -> Result<(), CacheError>;    // on detecting STORE_RESTORED or STORE_ROLLED_BACK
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
    /// `complete`: the store reported the object COMPLETE; becomes on_store.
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

// migrate.rs — 0128 decision 14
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
    pub old_head: OperationIdHex, pub new_head: OperationIdHex,
    pub rewritten: Vec<(OperationIdHex, OperationIdHex)>,      // as GcOutcome.rewritten
    pub workspaces: Vec<PathBuf>,                               // each .jj/working_copy rebound
}
/// Steps 1 to 4; step 5 is the daemon's, from the returned journal.
pub async fn migrate_to_reef(git_repo: &Repo, opts: MigrateOptions) -> Result<Migrated, MigrateError>;
pub fn resume_migration(root: &Path) -> Result<Option<MigrationJournal>, MigrateError>;   // at daemon start
pub async fn undo_migration(root: &Path, journal: &MigrationJournal) -> Result<(), MigrateError>; // MIGRATION_NOT_UNDOABLE
pub fn finish_migration(root: &Path) -> Result<(), MigrateError>;   // deletes .jj/repo.git-backend and *.git-backend
pub struct Migrated { pub journal: MigrationJournal, pub commits: u64, pub trees: u64, pub files: u64 }
/// Rewrites TreeState.tree_ids through git_map and Checkout.operation_id through the rewrite list.
fn rebind_working_copy(state_path: &Path, map: &GitMap<'_>, rewritten: &HashMap<OperationId, OperationId>) -> io::Result<()>;
```

## `reef-sync`

```rust
pub struct StoreClient { /* tonic channels for the five services, token, limits and epoch from GetStoreInfo */ }
impl StoreClient {
    pub async fn connect(remote: &Remote, token: &Secret) -> Result<Self, SyncError>;
    pub async fn info(&self) -> Result<StoreInfo, SyncError>;
    pub async fn repository(&self, repo: &str) -> Result<Repository, SyncError>;
    pub async fn list_refs(&self, repo: &str, filter: RefFilter) -> Result<RefsAt, SyncError>;
    /// FetchCommits; resumes on its own; reassembles parts; stages the stream in a temporary file
    /// under .jj/repo/store/reef/, then inserts only commits reachable from `want` (0127 decision 6);
    /// returns the wants the store lacks.
    pub async fn fetch_commits(&self, repo: &str, want: &[ObjectId], have: &[ObjectId], sink: &dyn ObjectSink)
        -> Result<Vec<ObjectId>, SyncError>;
    pub async fn fetch_objects(&self, repo: &str, want: Want, sink: &dyn ObjectSink) -> Result<Vec<ObjectId>, SyncError>;
    /// local_only → CheckObjects (stop at COMPLETE) → PutObjects (children first, 8 at once,
    /// objects over 1 MiB as parts from a probe's `received`) → mark_on_store for COMPLETE answers.
    pub async fn push_objects(&self, repo: &str, roots: &[ObjectId], cache: &ObjectCache) -> Result<PushStats, SyncError>;
    pub async fn update_refs(&self, repo: &str, updates: Vec<RefUpdate>, description: &str) -> Result<RefsUpdated, SyncError>;
    pub async fn put_attestations(&self, repo: &str, batch: Vec<Attestation>, changes: &[String]) -> Result<Vec<StoredAttestation>, SyncError>;
    pub fn subscribe(&self, repo: &str, after: Option<Position>) -> impl Stream<Item = Result<LogFrame, SyncError>>;
}
pub struct RefsAt { pub refs: Vec<RefState>, pub at: Position }
pub struct RefsUpdated { pub operation: Option<StoreOperation>, pub at: Position }

/// 0127 decision 13: checked on every response that carries a position, before any import.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Position { pub epoch: u64, pub sequence: u64 }
pub enum Seen { Newer, Same }
/// STORE_ROLLED_BACK for a lower epoch or sequence; STORE_RESTORED for a higher epoch. Either stops the follower.
pub fn check_position(last: Position, got: Position) -> Result<Seen, SyncError>;
/// ResetStorePosition: ListRefs, applied_sequence = its head_sequence, attestation_sequence = 0,
/// push what the store lost, new baseline. (on_store was already cleared when the follower stopped.)
pub async fn store_reset(client: &StoreClient, repo: &str, cache: &ObjectCache, db: &dyn RemoteStateStore) -> Result<Position, SyncError>;

#[derive(Debug)] pub struct StoreSource { /* client, repo, tokio Handle */ }
impl ObjectSource for StoreSource { /* one FetchObjects per call; R4.04 replaces the policy */ }

```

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
src/sync/mod.rs        Sync: one follower task per (repository, remote); owns StoreClient instances
src/sync/follow.rs     SubscribeStoreOperations → check_position → fetch_commits → a repository-thread job
                       that calls jj::import_remote_refs and commits one operation (attribute
                       reef.store-operation); on STORE_ROLLED_BACK or STORE_RESTORED stops until
                       ResetStorePosition
src/sync/clone.rs      CloneRepository
src/sync/push.rs       push_objects, update_refs, then the same import; sends each attestation with
                       the witnesses stored for it (attestation_witnesses)
src/landing/           LandChange's request id: a lock per (caller, request_id), then landing_requests
                       looked up before judging or queueing (0127 decision 14)
src/evidence/witness.rs  signs this daemon's witness when an attestation row is added (current
                       authority key, at the row's added_at), and at upgrade for older rows
                       added at or after that key's created_at; witness_time at every judgement
src/sync/resolver.rs   impl SourceResolver: remote.toml → StoreSource on the daemon's runtime
src/maintenance/migrate.rs   MigrateRepository: locks, jj::migrate_to_reef, 0128 decision 16's transaction
                       driven by db::idcolumns with the meta row reef-migration/<repo id>, undo, finish,
                       resume at start
src/db/idcolumns.rs    ID_COLUMNS: &[IdColumn { table, column, kind: Tree | Commit | Operation,
                       at_migration: Map | Keep | Drop }], NON_ID_COLUMNS: &[(&str, &str)]; test
                       `every_column_is_classified` applies every migration and checks pragma_table_info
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
| How far the store's log is applied, its epoch and sequence | `sync::follow` | `reef.sqlite3` `store_remotes` | `check_position`, status reads |
| Operation log, local bookmarks, working copies | jj, on the repository thread ([0012](../../adr/0012-daemon-process-model-and-threading.md)); migration rewrites them once | `.jj/repo/op_store`, `op_heads`, `<ws>/.jj/working_copy` | unchanged |
| The store's bookmarks as last seen | `jj::import_remote_refs` only | the jj view's remote bookmarks for the remote | revsets, `ListChanges` |
| Commit index | jj's default index, derived | `.jj/repo/index` | unchanged |
| Migration progress | `jj::migrate`, then the daemon's step 5 | `.jj/reef-migration.json` (deleted when done); `reef.sqlite3` `meta` row `reef-migration/<repo id>` | `resume_migration` at start |
| The kept git backend | `MigrateRepository`; deleted only by `--finish` | `.jj/repo.git-backend` | `--undo` |
| Which `reef.sqlite3` columns hold ids | `db/idcolumns.rs` | source | migration, the schema test |
| Shared refs, the store log, attestation sequences, epoch | the store (R4.02) | Postgres | `reef.store.v1` |
| Objects, remote | the store | object storage | `ObjectService` |
| Lifecycle of a change with a store ref | the store | its log attributes | mirrored into `lifecycle` by R4.07 |
| Evidence and provenance envelopes, with witnesses | whoever signed; stored by daemon and store; this daemon's witness by `evidence::witness` when a row is added | `reef.sqlite3` (`attestation_witnesses`); the store | `AttestationService`; `witness_time` at each judgement |
| Eviction state | R4.04 | a table it adds to `index.sqlite3` | not in R4.03 |
| Landing request ids, 24 hours | the landing service, under a lock per (caller, request id) | `reef.sqlite3` `landing_requests` | `LandChange` |

Rules that follow: only a checked pairing resolves an old id or aliases evidence, and a claim never shadows one; nothing but `ObjectCache::insert` writes a pack, and nobody scans, truncates or compacts a pack whose lock another instance holds; nothing but `import_remote_refs` writes a remote bookmark for a store; the daemon never writes a store ref except through `UpdateRefs`, and imports nothing from a response `check_position` refuses or a ref `import_remote_refs` cannot walk; `Backend::gc` never calls the network; only `on_store` rows are evicted, and after a partial walk only they are collected.
