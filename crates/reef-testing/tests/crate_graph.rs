//! Enforces the workspace's crate dependency direction (ADR 0033, which
//! supersedes 0007): `reef-daemon` → `reef-lib` → `reef-error`, and the
//! `reef` binary (`reef-vcs`) → `reef-client` → `reef-api` and
//! `reef-error`, with nothing that links jj-lib anywhere in `reef`'s
//! dependency graph (R2.05). `reef-testing` stands apart so any crate can
//! dev-depend on it, `reef-api`, the API schema, depends on no Reef crate
//! (ADR 0029), and `reef-broker`, the subscription broker the store reuses,
//! depends on none either and links neither jj-lib nor gRPC (R2.22, ADR
//! 0038). `reef-web`, the web UI's embedded assets, depends on nothing, and
//! only the daemon links it, so the `reef` binary does not carry them (R2.18).
//! `reef-evidence`, the evidence format, depends on no Reef crate but
//! `reef-error` and links neither jj-lib, gRPC, tokio nor SQLite; the
//! daemon and the client depend on it (R3.01, ADR 0055). `reef-executor`,
//! the reference executor, is a client like `reef-vcs`: it reaches the
//! daemon only through `reef-client`, links no jj-lib, and `reef-vcs`
//! depends on it for `reef executor` (R3.06, ADR 0060). `reef-policy`,
//! the policy format and evaluator, follows `reef-evidence`'s rule: no Reef
//! crate but `reef-error`, and no jj-lib, gRPC, tokio or SQLite; the daemon
//! and `reef-vcs` depend on it (R3.07, ADR 0061). `reef-sync`, the store
//! client the daemon links and `reef` does not, connects through
//! `reef-client` and links no jj-lib and no `reef-lib` (R4.03, ADR 0127).

#![allow(
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::process::Command;

use serde_json::Value;

const MEMBERS: [&str; 20] = [
    "reef-api",
    "reef-broker",
    "reef-client",
    "reef-daemon",
    "reef-error",
    "reef-evidence",
    "reef-executor",
    "reef-lib",
    "reef-objects",
    "reef-pack",
    "reef-policy",
    "reef-shell",
    "reef-store",
    "reef-store-core",
    "reef-store-testing",
    "reef-symbols",
    "reef-sync",
    "reef-testing",
    "reef-vcs",
    "reef-web",
];

/// What the `reef` binary and the thin client must never link: the daemon,
/// the jj layer, and what only they need (R2.05), including the web UI's
/// assets (R2.18), and the remote listener's certificate generator
/// (R2.08).
const NOT_IN_THE_CLIENT: [&str; 17] = [
    "jj-lib",
    // The crates jj-lib 0.47 split out of itself, so a direct dependency on
    // one cannot bypass the jj-lib entry.
    "jj-core",
    "jj-default-index",
    "jj-dsl",
    "jj-git-backend",
    "jj-local-util",
    "reef-lib",
    "reef-daemon",
    "gix",
    "rusqlite",
    "notify",
    "watchman_client",
    "reef-symbols",
    "tree-sitter",
    "reef-web",
    "rcgen",
    "reef-sync",
];

/// TLS backends no shipped binary may link (R2.08, ADR 0049): rustls runs on
/// ring; `aws-lc-sys` needs `CMake` and is heavier on musl, and `OpenSSL` is a
/// system dependency.
const NO_TLS_BACKEND: [&str; 4] = ["aws-lc-rs", "aws-lc-sys", "openssl", "openssl-sys"];

fn metadata() -> Value {
    run_metadata(&["--no-deps"])
}

/// `cargo metadata` with the resolve graph, every feature of every member
/// on, so no feature can pull the daemon in unseen.
fn resolved_metadata() -> Value {
    run_metadata(&["--all-features"])
}

fn run_metadata(extra: &[&str]) -> Value {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .args(["metadata", "--format-version", "1"])
        .args(extra)
        .arg("--manifest-path")
        .arg(&manifest)
        .output()
        .expect("failed to run cargo metadata");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("cargo metadata output is not JSON")
}

fn package<'a>(metadata: &'a Value, name: &str) -> &'a Value {
    metadata["packages"]
        .as_array()
        .expect("packages is an array")
        .iter()
        .find(|p| p["name"] == name)
        .unwrap_or_else(|| panic!("package {name} not found"))
}

/// Dependencies of `name` as `(dependency name, kind)`, where kind is
/// `"normal"`, `"dev"`, or `"build"`.
fn dependencies(metadata: &Value, name: &str) -> Vec<(String, String)> {
    package(metadata, name)["dependencies"]
        .as_array()
        .expect("dependencies is an array")
        .iter()
        .map(|d| {
            let dep = d["name"].as_str().expect("dependency name").to_owned();
            let kind = d["kind"].as_str().unwrap_or("normal").to_owned();
            (dep, kind)
        })
        .collect()
}

fn assert_no_dependency(metadata: &Value, from: &str, to: &str) {
    let found: Vec<_> = dependencies(metadata, from)
        .into_iter()
        .filter(|(dep, _)| dep == to)
        .collect();
    assert!(
        found.is_empty(),
        "{from} must not depend on {to}, found {found:?}"
    );
}

/// What the broker must never link (R2.22): it is the store's as much as
/// the daemon's, so nothing of jj, gRPC or the daemon's database.
const NOT_IN_THE_BROKER: [&str; 11] = [
    "jj-lib",
    "jj-core",
    "jj-default-index",
    "jj-dsl",
    "jj-git-backend",
    "jj-local-util",
    "tonic",
    "prost",
    "rusqlite",
    "gix",
    "hyper",
];

/// What the symbol extractor must not link (R2.14, ADR 0042): it takes bytes
/// and returns symbols, for the daemon, the store and structural merge alike.
const NOT_IN_SYMBOLS: [&str; 11] = [
    "jj-lib",
    "jj-core",
    "jj-default-index",
    "jj-dsl",
    "jj-git-backend",
    "jj-local-util",
    "tonic",
    "rusqlite",
    "gix",
    "hyper",
    "tokio",
];

/// What the evidence format must not link (R3.01, ADR 0055): executors and
/// the phase-four store read it without the client, the daemon, or jj.
const NOT_IN_EVIDENCE: [&str; 13] = [
    "jj-lib",
    "jj-core",
    "jj-default-index",
    "jj-dsl",
    "jj-git-backend",
    "jj-local-util",
    "tonic",
    "prost",
    "rusqlite",
    "gix",
    "hyper",
    "tokio",
    "reef-api",
];

/// What the object format must not link (R4.03, ADR 0128): the executor and the store read
/// and write objects without jj, gRPC, tokio or SQLite.
const NOT_IN_OBJECTS: [&str; 12] = [
    "jj-lib",
    "jj-core",
    "jj-default-index",
    "jj-dsl",
    "jj-git-backend",
    "jj-local-util",
    "tonic",
    "prost",
    "rusqlite",
    "gix",
    "hyper",
    "tokio",
];

/// What the local object cache must not link (R4.03, ADR 0128): it holds packs and the SQLite
/// index without jj, gRPC or tokio.
const NOT_IN_PACK: [&str; 8] = [
    "jj-lib",
    "jj-core",
    "jj-default-index",
    "jj-dsl",
    "jj-git-backend",
    "jj-local-util",
    "tonic",
    "tokio",
];

/// What the store's protocol core must not link (R4.02, ADR 0129 decision 1):
/// storage, TLS, a daemon, jj, or a service it only talks to over gRPC. It
/// names nothing `reef-api`'s edge already reaches (tonic, hyper, hyper-util,
/// h2, axum, tower, tokio).
const NOT_IN_STORE_CORE: [&str; 21] = [
    "jj-lib",
    "jj-core",
    "jj-default-index",
    "jj-dsl",
    "jj-git-backend",
    "jj-local-util",
    "reef-lib",
    "reef-daemon",
    "reef-pack",
    "reef-broker",
    "reef-client",
    "rusqlite",
    "gix",
    "tokio-postgres",
    "postgres-protocol",
    "deadpool-postgres",
    "prometheus-client",
    "rustls",
    "tokio-rustls",
    "rcgen",
    "quick-xml",
];

#[test]
fn workspace_members_are_the_listed_crates() {
    let metadata = metadata();
    let mut members: Vec<&str> = metadata["packages"]
        .as_array()
        .expect("packages is an array")
        .iter()
        .map(|p| p["name"].as_str().expect("package name"))
        .collect();
    members.sort_unstable();
    assert_eq!(members, MEMBERS);
}

/// The Reef crates `name` depends on with `kind` (`normal` or `build`).
fn reef_dependencies(metadata: &Value, name: &str, kinds: &[&str]) -> Vec<String> {
    let mut found: Vec<String> = dependencies(metadata, name)
        .into_iter()
        .filter(|(dep, kind)| dep.starts_with("reef-") && kinds.contains(&kind.as_str()))
        .map(|(dep, _)| dep)
        .collect();
    found.sort();
    found.dedup();
    found
}

/// R4.02: the store's crates.
fn store_edges(metadata: &Value, shipped: &[&str]) {
    // R4.02: the store's protocol rules live once in reef-store-core, and
    // MemoryStore drives them.
    assert_eq!(
        reef_dependencies(metadata, "reef-store-core", shipped),
        ["reef-api", "reef-evidence", "reef-objects"]
    );
    // The server, whose edges grow with what it serves.
    assert_eq!(
        reef_dependencies(metadata, "reef-store", shipped),
        [
            "reef-api",
            "reef-client",
            "reef-error",
            "reef-evidence",
            "reef-objects",
            "reef-store-core"
        ]
    );
    assert_eq!(
        reef_dependencies(metadata, "reef-store-testing", shipped),
        [
            "reef-api",
            "reef-evidence",
            "reef-objects",
            "reef-store-core"
        ]
    );
}

/// R2.05 test 1: the edges between Reef crates that keep the client thin.
#[test]
fn crate_edges() {
    let metadata = metadata();
    let shipped = ["normal", "build"];
    assert_eq!(
        reef_dependencies(&metadata, "reef-error", &shipped),
        Vec::<String>::new()
    );
    assert_eq!(
        reef_dependencies(&metadata, "reef-client", &shipped),
        ["reef-api", "reef-error", "reef-evidence"]
    );
    assert_eq!(
        reef_dependencies(&metadata, "reef-lib", &shipped),
        ["reef-error", "reef-objects", "reef-pack"]
    );
    assert_eq!(
        reef_dependencies(&metadata, "reef-vcs", &shipped),
        [
            "reef-api",
            "reef-client",
            "reef-error",
            "reef-executor",
            "reef-policy"
        ]
    );
    // R3.39: the desktop shell's core is a client of the daemon too; the
    // Tauri app (`shell/`) is outside the workspace.
    assert_eq!(
        reef_dependencies(&metadata, "reef-shell", &shipped),
        ["reef-api", "reef-client"]
    );
    // R3.06: the reference executor is a client of the daemon; R4.03 moves its git object
    // hashing to `reef-objects`.
    assert_eq!(
        reef_dependencies(&metadata, "reef-executor", &shipped),
        [
            "reef-api",
            "reef-client",
            "reef-error",
            "reef-evidence",
            "reef-objects"
        ]
    );
    store_edges(&metadata, &shipped);
    // R4.03: the store client takes its TLS connection and token from reef-client and the
    // protocol's limits from the core.
    assert_eq!(
        reef_dependencies(&metadata, "reef-sync", &shipped),
        [
            "reef-api",
            "reef-client",
            "reef-error",
            "reef-evidence",
            "reef-objects",
            "reef-pack",
            "reef-store-core"
        ]
    );
    assert_eq!(
        reef_dependencies(&metadata, "reef-broker", &shipped),
        Vec::<String>::new()
    );
    assert!(
        reef_dependencies(&metadata, "reef-daemon", &shipped).contains(&"reef-broker".to_owned()),
        "the daemon serves subscriptions through the broker"
    );
    assert_eq!(
        reef_dependencies(&metadata, "reef-symbols", &shipped),
        Vec::<String>::new()
    );
    assert!(
        reef_dependencies(&metadata, "reef-daemon", &shipped).contains(&"reef-symbols".to_owned()),
        "the daemon extracts symbols"
    );
    // R3.01: the evidence format depends on reef-error alone, and the
    // daemon and the client on it.
    assert_eq!(
        reef_dependencies(&metadata, "reef-evidence", &shipped),
        ["reef-error"]
    );
    assert!(
        reef_dependencies(&metadata, "reef-daemon", &shipped).contains(&"reef-evidence".to_owned()),
        "the daemon checks evidence"
    );
    assert!(
        reef_dependencies(&metadata, "reef-daemon", &shipped).contains(&"reef-sync".to_owned()),
        "the daemon pushes to a store"
    );
    // R4.03: the local object cache depends on the object format and the shared error type.
    assert_eq!(
        reef_dependencies(&metadata, "reef-pack", &shipped),
        ["reef-error", "reef-objects"]
    );
    // R3.07: the policy evaluator depends on reef-error alone, and the
    // daemon evaluates with it.
    assert_eq!(
        reef_dependencies(&metadata, "reef-policy", &shipped),
        ["reef-error"]
    );
    assert!(
        reef_dependencies(&metadata, "reef-daemon", &shipped).contains(&"reef-policy".to_owned()),
        "the daemon evaluates policy"
    );
    // R2.18: the assets crate depends on nothing at all, and the daemon
    // embeds it.
    assert_eq!(dependencies(&metadata, "reef-web"), Vec::new());
    assert!(
        reef_dependencies(&metadata, "reef-daemon", &shipped).contains(&"reef-web".to_owned()),
        "the daemon serves the web UI's assets"
    );
}

/// R2.05 test 2: nothing the daemon or the jj layer links is reachable from
/// the `reef` binary or the thin client over normal and build edges, on any
/// target. Dev-dependencies (tests) are free to use them.
#[test]
fn reef_binary_has_no_jj_lib() {
    let metadata = resolved_metadata();
    for root in ["reef-vcs", "reef-client", "reef-executor", "reef-shell"] {
        let reached = assert_unreachable(&metadata, root, &NOT_IN_THE_CLIENT, false);
        assert!(reached > 20, "{root}: only {reached} packages reached");
    }
}

/// R3.39: the desktop shell's core builds and is tested on every platform,
/// so no UI toolkit is reachable from it; the Tauri app in `shell/` holds them.
#[test]
fn reef_shell_links_no_ui_toolkit() {
    let metadata = resolved_metadata();
    let reached = assert_unreachable(
        &metadata,
        "reef-shell",
        &["tauri", "wry", "tao", "objc2"],
        false,
    );
    assert!(reached > 20, "reef-shell: only {reached} packages reached");
}

/// R2.08: `reef` and `reef-daemon` reach rustls through ring only, whatever
/// features are on.
#[test]
fn tls_is_ring_only() {
    let metadata = resolved_metadata();
    // `reef-evidence` with its `sigstore` feature (R3.42): `sigstore-verify`
    // without its default aws-lc backend, on Reef's ring provider.
    for root in [
        "reef-vcs",
        "reef-daemon",
        "reef-client",
        "reef-evidence",
        "reef-store-core",
        "reef-store",
        "reef-sync",
    ] {
        assert_unreachable(&metadata, root, &NO_TLS_BACKEND, false);
    }
}

/// R2.22 test 18: the broker links nothing of jj, gRPC or the daemon's
/// database, and no Reef crate, over normal and build edges.
#[test]
fn reef_symbols_links_no_jj_grpc_or_sqlite() {
    let metadata = resolved_metadata();
    let reached = assert_unreachable(&metadata, "reef-symbols", &NOT_IN_SYMBOLS, true);
    assert!(reached > 5, "reef-symbols: only {reached} packages reached");
}

/// R3.01: the evidence format links nothing of jj, gRPC, tokio or SQLite,
/// and no Reef crate but `reef-error`; R3.42's `sigstore` feature included,
/// since the metadata resolves every feature.
#[test]
fn reef_evidence_links_no_jj_grpc_or_sqlite() {
    let metadata = resolved_metadata();
    let reached = assert_unreachable_but(
        &metadata,
        "reef-evidence",
        &NOT_IN_EVIDENCE,
        &["reef-error"],
    );
    assert!(
        reached > 5,
        "reef-evidence: only {reached} packages reached"
    );
}

/// R4.01: the store conformance crate links no jj-lib, reef-lib or reef-daemon (ADR 0127
/// decision 16).
#[test]
fn reef_store_testing_links_no_jj_lib_or_daemon() {
    let metadata = resolved_metadata();
    let reached = assert_unreachable(
        &metadata,
        "reef-store-testing",
        &[
            "jj-lib",
            "jj-core",
            "jj-default-index",
            "jj-dsl",
            "jj-git-backend",
            "jj-local-util",
            "reef-lib",
            "reef-daemon",
        ],
        false,
    );
    assert!(
        reached > 5,
        "reef-store-testing: only {reached} packages reached"
    );
}

/// R4.02: the protocol core links no storage, TLS, jj or daemon, and no Reef
/// crate but those its edges name (ADR 0129 decision 1).
#[test]
fn reef_store_core_links_no_storage_tls_or_jj() {
    let metadata = resolved_metadata();
    let reached = assert_unreachable_but(
        &metadata,
        "reef-store-core",
        &NOT_IN_STORE_CORE,
        &["reef-api", "reef-error", "reef-evidence", "reef-objects"],
    );
    assert!(
        reached > 5,
        "reef-store-core: only {reached} packages reached"
    );
    assert_unreachable(&metadata, "reef-store-core", &NO_TLS_BACKEND, false);
}

/// R4.02: the store server links no jj, daemon or local database, and neither
/// test crate (ADR 0129 decision 1).
#[test]
fn reef_store_links_no_jj_or_daemon() {
    let metadata = resolved_metadata();
    let reached = assert_unreachable(
        &metadata,
        "reef-store",
        &[
            "jj-lib",
            "jj-core",
            "jj-default-index",
            "jj-dsl",
            "jj-git-backend",
            "jj-local-util",
            "reef-lib",
            "reef-daemon",
            "reef-pack",
            "rusqlite",
            "gix",
            "reef-store-testing",
            "reef-testing",
        ],
        false,
    );
    assert!(reached > 5, "reef-store: only {reached} packages reached");
}

/// R4.03: the store client links no jj-lib, reef-lib or reef-daemon. It pushes from
/// `reef-pack`'s cache, whose index is SQLite.
#[test]
fn reef_sync_links_no_jj_lib_or_daemon() {
    let metadata = resolved_metadata();
    let reached = assert_unreachable(
        &metadata,
        "reef-sync",
        &[
            "jj-lib",
            "jj-core",
            "jj-default-index",
            "jj-dsl",
            "jj-git-backend",
            "jj-local-util",
            "gix",
            "reef-lib",
            "reef-daemon",
        ],
        false,
    );
    assert!(reached > 20, "reef-sync: only {reached} packages reached");
}

/// R4.02: the publishable store crates reach no unpublished crate, so
/// `cargo package` works (ADR 0129 decision 1).
#[test]
fn store_crates_reach_no_unpublished_crate() {
    let metadata = resolved_metadata();
    assert_publishable(&metadata, "reef-store-core");
    assert_publishable(&metadata, "reef-store");
    assert_publishable(&metadata, "reef-sync");
}

fn assert_publishable(metadata: &Value, root: &str) {
    let reachable = reachable_packages(metadata, root);
    let mut unpublished: Vec<&str> = reachable
        .iter()
        .copied()
        .filter(|name| {
            package(metadata, name)["publish"]
                .as_array()
                .is_some_and(Vec::is_empty)
        })
        .collect();
    unpublished.sort_unstable();
    unpublished.dedup();
    assert!(
        unpublished.is_empty(),
        "{root} reaches unpublished crates: {unpublished:?}"
    );
}

/// The names of every package reachable from `root` over normal and build
/// edges on every target, including `root`.
fn reachable_packages<'a>(metadata: &'a Value, root: &str) -> Vec<&'a str> {
    let names: BTreeMap<&str, &str> = metadata["packages"]
        .as_array()
        .expect("packages is an array")
        .iter()
        .map(|p| {
            (
                p["id"].as_str().expect("id"),
                p["name"].as_str().expect("name"),
            )
        })
        .collect();
    let nodes: BTreeMap<&str, &Value> = metadata["resolve"]["nodes"]
        .as_array()
        .expect("resolve.nodes is an array")
        .iter()
        .map(|node| (node["id"].as_str().expect("node id"), node))
        .collect();
    let start = names
        .iter()
        .find_map(|(id, name)| (*name == root).then_some(*id))
        .unwrap_or_else(|| panic!("package {root} not found"));
    let mut seen = std::collections::BTreeSet::new();
    let mut queue = VecDeque::from([start]);
    seen.insert(start);
    while let Some(id) = queue.pop_front() {
        for dep in nodes[id]["deps"].as_array().expect("deps is an array") {
            let shipped = dep["dep_kinds"]
                .as_array()
                .expect("dep_kinds is an array")
                .iter()
                .any(|kind| kind["kind"].is_null() || kind["kind"] == "build");
            let pkg = dep["pkg"].as_str().expect("dep pkg");
            if shipped && seen.insert(pkg) {
                queue.push_back(pkg);
            }
        }
    }
    seen.into_iter().map(|id| names[id]).collect()
}

/// R4.03: the object format links nothing of jj, gRPC, tokio or SQLite, and no Reef crate
/// but `reef-error`, its `git` feature included.
#[test]
fn reef_objects_links_no_jj_grpc_tokio_or_sqlite() {
    let metadata = resolved_metadata();
    let reached =
        assert_unreachable_but(&metadata, "reef-objects", &NOT_IN_OBJECTS, &["reef-error"]);
    assert!(reached > 1, "reef-objects: only {reached} packages reached");
}

/// R4.03: the local object cache links no jj, gRPC or tokio, and no Reef crate but
/// `reef-objects` and `reef-error`.
#[test]
fn reef_pack_links_no_jj_tokio_or_tonic() {
    let metadata = resolved_metadata();
    let reached = assert_unreachable_but(
        &metadata,
        "reef-pack",
        &NOT_IN_PACK,
        &["reef-error", "reef-objects"],
    );
    assert!(reached > 5, "reef-pack: only {reached} packages reached");
}

/// R3.07: the policy evaluator links nothing of jj, gRPC, tokio or SQLite,
/// and no Reef crate but `reef-error`.
#[test]
fn reef_policy_links_no_jj_grpc_or_sqlite() {
    let metadata = resolved_metadata();
    let reached =
        assert_unreachable_but(&metadata, "reef-policy", &NOT_IN_EVIDENCE, &["reef-error"]);
    assert!(reached > 5, "reef-policy: only {reached} packages reached");
}

#[test]
fn reef_broker_links_no_jj_or_grpc() {
    let metadata = resolved_metadata();
    let reached = assert_unreachable(&metadata, "reef-broker", &NOT_IN_THE_BROKER, true);
    assert!(reached > 1, "reef-broker: only {reached} packages reached");
}

/// Walks `root`'s normal and build edges on every target, failing with the
/// path to the first package in `forbidden` it reaches, or with
/// `no_reef_crates` the first Reef crate; returns how many packages it
/// reached.
fn assert_unreachable(
    metadata: &Value,
    root: &str,
    forbidden: &[&str],
    no_reef_crates: bool,
) -> usize {
    if no_reef_crates {
        assert_unreachable_but(metadata, root, forbidden, &[])
    } else {
        walk(metadata, root, forbidden, None)
    }
}

/// [`assert_unreachable`] with no Reef crate but those in `allowed`.
fn assert_unreachable_but(
    metadata: &Value,
    root: &str,
    forbidden: &[&str],
    allowed: &[&str],
) -> usize {
    walk(metadata, root, forbidden, Some(allowed))
}

/// The walk of [`assert_unreachable`]: with `reef_allowed`, every Reef
/// crate not in it is forbidden too.
fn walk(metadata: &Value, root: &str, forbidden: &[&str], reef_allowed: Option<&[&str]>) -> usize {
    let names: BTreeMap<&str, &str> = metadata["packages"]
        .as_array()
        .expect("packages is an array")
        .iter()
        .map(|p| {
            (
                p["id"].as_str().expect("id"),
                p["name"].as_str().expect("name"),
            )
        })
        .collect();
    let nodes: BTreeMap<&str, &Value> = metadata["resolve"]["nodes"]
        .as_array()
        .expect("resolve.nodes is an array")
        .iter()
        .map(|node| (node["id"].as_str().expect("node id"), node))
        .collect();
    let id_of = |name: &str| {
        names
            .iter()
            .find_map(|(id, n)| (*n == name).then_some(*id))
            .unwrap_or_else(|| panic!("package {name} not found"))
    };
    // Breadth first, remembering how each package was reached.
    let mut via: BTreeMap<&str, &str> = BTreeMap::new();
    let start = id_of(root);
    let mut queue = VecDeque::from([start]);
    via.insert(start, start);
    while let Some(id) = queue.pop_front() {
        let name = names[id];
        let reef_crate = id != start && name.starts_with("reef-");
        let reef_forbidden =
            reef_crate && reef_allowed.is_some_and(|allowed| !allowed.contains(&name));
        if forbidden.contains(&name) || reef_forbidden {
            let mut path = vec![name];
            let mut at = id;
            while via[at] != at {
                at = via[at];
                path.push(names[at]);
            }
            path.reverse();
            panic!("{root} reaches {name}: {}", path.join(" -> "));
        }
        for dep in nodes[id]["deps"].as_array().expect("deps is an array") {
            let shipped = dep["dep_kinds"]
                .as_array()
                .expect("dep_kinds is an array")
                .iter()
                .any(|kind| kind["kind"].is_null() || kind["kind"] == "build");
            let pkg = dep["pkg"].as_str().expect("dep pkg");
            if shipped && !via.contains_key(pkg) {
                via.insert(pkg, id);
                queue.push_back(pkg);
            }
        }
    }
    via.len()
}

#[test]
fn reef_lib_depends_on_no_higher_crate() {
    let metadata = metadata();
    for higher in ["reef-daemon", "reef-vcs", "reef-client"] {
        assert_no_dependency(&metadata, "reef-lib", higher);
    }
}

#[test]
fn reef_api_depends_on_no_reef_crate() {
    let metadata = metadata();
    let reef_deps: Vec<_> = dependencies(&metadata, "reef-api")
        .into_iter()
        .filter(|(dep, _)| dep.starts_with("reef-"))
        .collect();
    assert!(
        reef_deps.is_empty(),
        "reef-api must not depend on other reef crates, found {reef_deps:?}"
    );
    assert_no_dependency(&metadata, "reef-lib", "reef-api");
}

#[test]
fn the_daemon_and_the_cli_depend_on_reef_api() {
    let metadata = metadata();
    for crate_name in ["reef-daemon", "reef-vcs"] {
        assert!(
            dependencies(&metadata, crate_name)
                .iter()
                .any(|(dep, kind)| dep == "reef-api" && kind == "normal"),
            "{crate_name} must depend on reef-api"
        );
    }
}

#[test]
fn reef_daemon_does_not_depend_on_reef_vcs() {
    let metadata = metadata();
    assert_no_dependency(&metadata, "reef-daemon", "reef-vcs");
}

#[test]
fn reef_testing_has_no_non_dev_reef_dependency() {
    let metadata = metadata();
    let reef_deps: Vec<_> = dependencies(&metadata, "reef-testing")
        .into_iter()
        .filter(|(dep, kind)| dep.starts_with("reef-") && kind != "dev")
        .collect();
    assert!(
        reef_deps.is_empty(),
        "reef-testing must not depend on other reef crates, found {reef_deps:?}"
    );
}
