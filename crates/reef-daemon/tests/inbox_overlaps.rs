//! Pairs of active workspaces whose changes change the same files, in the
//! inbox (#515): one Watching item per pair, keyed by the two workspace ids,
//! never raised, gone when the pair ends or one change lands, at most 20 of
//! them. Workspaces write and snapshot explicitly; nothing here waits for
//! the watcher.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

mod common;

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jj_lib::backend::CommitId;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use reef_api::v1::{
    self, CreateWorkspaceRequest, GetInboxRequest, GetWorkspaceMapRequest, GetWorkspaceMapResponse,
    GetWorkspaceRequest, ListWorkspacesRequest, WatchInboxRequest, Workspace,
};
use reef_daemon::client::Client;
use reef_daemon::testing::{SyntheticRepo, TestDaemon, no_automatic_snapshots, test_settings};
use reef_testing::synth::Preset;

/// The brief's cap, `map::MAX_INBOX_PAIRS` (#515, decision 3).
const MAX_PAIRS: usize = 20;

async fn fixture() -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    init_main(&repo.root);
    (daemon, repo)
}

/// Points `main` at the head's tree as an empty commit written two hours
/// ago, as `tests/workspace_map.rs` does.
fn init_main(root: &Path) {
    use jj_lib::backend::{MillisSinceEpoch, Signature, Timestamp};
    let repo = load(root);
    let head = repo
        .view()
        .get_wc_commit_id(jj_lib::ref_name::WorkspaceName::DEFAULT)
        .unwrap()
        .clone();
    let at = seconds_since_epoch() - 2 * 60 * 60;
    let signature = Signature {
        name: "Reef Test".to_owned(),
        email: "reef-test@example.com".to_owned(),
        timestamp: Timestamp {
            timestamp: MillisSinceEpoch(at * 1_000),
            tz_offset: 0,
        },
    };
    let mut tx = repo.start_transaction();
    let store = tx.repo().store().clone();
    let head = pollster::block_on(store.get_commit_async(&head)).unwrap();
    let commit = pollster::block_on(
        tx.repo_mut()
            .new_commit(vec![head.id().clone()], head.tree())
            .set_author(signature.clone())
            .set_committer(signature)
            .write(),
    )
    .unwrap();
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(commit.id().clone()));
    pollster::block_on(tx.commit("main")).unwrap();
}

/// The repository at `root`, loaded at its head with jj-lib.
fn load(root: &Path) -> std::sync::Arc<ReadonlyRepo> {
    use jj_lib::default_backend_factories::{
        default_backend_factories, default_working_copy_factories,
    };
    let settings = test_settings();
    let workspace = jj_lib::default_backend_factories::default_workspace_loader_factory()
        .create(root)
        .unwrap()
        .load(
            &settings,
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
    pollster::block_on(workspace.repo_loader().load_at_head(None)).unwrap()
}

/// Moves the local `main` bookmark to `commit` outside the daemon.
fn point_main(root: &Path, commit: &str) {
    let repo = load(root);
    let mut tx = repo.start_transaction();
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("main"),
        RefTarget::normal(CommitId::try_from_hex(commit).unwrap()),
    );
    pollster::block_on(tx.commit("point main")).unwrap();
}

/// Unix seconds now.
fn seconds_since_epoch() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
}

async fn create(client: &Client, repo: &str, owner: &str, new_on: Option<&str>) -> Workspace {
    client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.to_owned(),
            owner: owner.to_owned(),
            start: new_on.map(|on| v1::create_workspace_request::Start::NewOn(on.to_owned())),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap()
}

/// Writes `text` to `file` in `ws` and snapshots it.
async fn write(client: &Client, ws: &Workspace, file: &str, text: &str) {
    let path = Path::new(&ws.path).join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    client.snapshot_workspace("", &ws.id, "").await.unwrap();
}

/// Removes `file` in `ws` and snapshots it.
async fn remove(client: &Client, ws: &Workspace, file: &str) {
    std::fs::remove_file(Path::new(&ws.path).join(file)).unwrap();
    client.snapshot_workspace("", &ws.id, "").await.unwrap();
}

/// `repo`'s section of `GetInbox`.
async fn inbox(client: &Client, repo: &str) -> v1::InboxSection {
    client
        .get_inbox(GetInboxRequest {
            repos: vec![repo.to_owned()],
            ..GetInboxRequest::default()
        })
        .await
        .unwrap()
        .sections
        .remove(0)
}

/// The pairs an inbox section lists.
fn pairs(section: &v1::InboxSection) -> Vec<&v1::InboxItem> {
    section
        .watching
        .iter()
        .filter(|item| item.reason() == v1::InboxReason::Overlap)
        .collect()
}

/// The two workspace ids a pair's key names.
fn pair_ids(key: &str) -> (&str, &str) {
    let object = key.rsplit_once(':').unwrap().1;
    object.split_once('-').unwrap()
}

/// The pair key of two workspace ids, the smaller first.
fn key_of(repo: &str, one: &str, other: &str) -> String {
    let (first, second) = if one < other {
        (one, other)
    } else {
        (other, one)
    };
    format!("overlap:{repo}:{first}-{second}")
}

/// `ws` as `GetWorkspace` reads it.
async fn inspected(client: &Client, ws: &Workspace) -> Workspace {
    client
        .get_workspace(GetWorkspaceRequest {
            workspace: ws.id.clone(),
            skip_disk_usage: true,
            ..GetWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap()
}

/// The pairs `GetWorkspaceMap`'s response forms, as `map-logic.ts`'s
/// `pairs` reads it: `{W, P}` when either listed workspace's overlap names
/// the other, active in both directions.
fn map_pairs(found: &GetWorkspaceMapResponse) -> BTreeSet<(String, String)> {
    let listed: BTreeSet<&str> = found
        .workspaces
        .iter()
        .map(|workspace| workspace.workspace_id.as_str())
        .collect();
    let mut pairs = BTreeSet::new();
    for workspace in &found.workspaces {
        for overlap in &workspace.overlaps {
            if !overlap.active || !listed.contains(overlap.workspace_id.as_str()) {
                continue;
            }
            let (first, second) = if workspace.workspace_id < overlap.workspace_id {
                (workspace.workspace_id.clone(), overlap.workspace_id.clone())
            } else {
                (overlap.workspace_id.clone(), workspace.workspace_id.clone())
            };
            pairs.insert((first, second));
        }
    }
    pairs
}

/// Rows in the raise ledger: a Watching item writes none.
fn raises(daemon: &TestDaemon) -> i64 {
    let ledger = rusqlite::Connection::open(daemon.state_dir().join("reef.sqlite3")).unwrap();
    ledger
        .query_row("SELECT count(*) FROM inbox_raises", [], |row| row.get(0))
        .unwrap()
}

// 10
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_is_one_watching_item() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a", None).await;
    let b = create(client, &repo.id, "agent-b", None).await;
    write(client, &a, "src/shared.rs", "a\n").await;
    write(client, &a, "src/a.rs", "a\n").await;
    write(client, &b, "src/shared.rs", "b\n").await;

    let section = inbox(client, &repo.id).await;
    assert!(section.needs_you_now.is_empty(), "{section:?}");
    let items = pairs(&section);
    assert_eq!(items.len(), 1, "{section:?}");
    let item = items[0];
    let (low, high) = if a.id < b.id { (&a, &b) } else { (&b, &a) };
    assert_eq!(item.key, key_of(&repo.id, &a.id, &b.id));
    assert_eq!(item.bucket(), v1::InboxBucket::Watching);
    assert_eq!(item.raised, 0, "a pair is never raised");
    assert_eq!(
        item.headline,
        format!(
            "{} ({}) and {} ({}) both change src/shared.rs",
            &low.id[..8],
            low.owner,
            &high.id[..8],
            high.owner
        )
    );
    assert!(!item.headline.contains("more"));
    assert_eq!(item.change_id, "");
    assert_eq!(item.commit_id, "");
    assert_eq!(item.next, ["reef", "ws", "map", "--repo", repo.id.as_str()]);

    let v1::inbox_item::Record::Overlap(message) = item.record.as_ref().unwrap() else {
        panic!("{item:?}");
    };
    let first = message.first.as_ref().unwrap();
    let second = message.second.as_ref().unwrap();
    assert_eq!(first.workspace_id, low.id);
    assert_eq!(first.owner, low.owner);
    assert_eq!(second.workspace_id, high.id);
    assert_eq!(second.owner, high.owner);
    assert_eq!(first.change_id, inspected(client, low).await.change_id);
    assert_eq!(second.change_id, inspected(client, high).await.change_id);
    assert_eq!(message.paths, ["src/shared.rs"]);
    assert_eq!(message.path_count, 1);
    daemon.stop().await;
}

// 11
#[tokio::test(flavor = "multi_thread")]
async fn it_agrees_with_the_map() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a", None).await;
    let b = create(client, &repo.id, "agent-b", None).await;
    let c = create(client, &repo.id, "agent-c", None).await;
    write(client, &a, "x.rs", "a\n").await;
    write(client, &b, "x.rs", "b\n").await;
    write(client, &b, "y.rs", "b\n").await;
    write(client, &c, "y.rs", "c\n").await;

    let found = client
        .get_workspace_map(GetWorkspaceMapRequest {
            repo: repo.id.clone(),
            ..GetWorkspaceMapRequest::default()
        })
        .await
        .unwrap();
    let from_map: BTreeSet<(String, String)> = map_pairs(&found);
    assert_eq!(
        from_map,
        BTreeSet::from([
            {
                let (one, other) = if a.id < b.id {
                    (&a.id, &b.id)
                } else {
                    (&b.id, &a.id)
                };
                (one.clone(), other.clone())
            },
            {
                let (one, other) = if b.id < c.id {
                    (&b.id, &c.id)
                } else {
                    (&c.id, &b.id)
                };
                (one.clone(), other.clone())
            },
        ]),
        "A and B on x.rs, B and C on y.rs"
    );
    let from_inbox: BTreeSet<(String, String)> = pairs(&inbox(client, &repo.id).await)
        .iter()
        .map(|item| {
            let (first, second) = pair_ids(&item.key);
            (first.to_owned(), second.to_owned())
        })
        .collect();
    assert_eq!(from_inbox, from_map);
    daemon.stop().await;
}

// 12
#[tokio::test(flavor = "multi_thread")]
async fn stacked_and_landed_work_forms_no_pair() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a", None).await;
    write(client, &a, "src/shared.rs", "a\n").await;
    // B's change rests on A's: stacked work is no pair.
    let b = create(client, &repo.id, "agent-b", Some(&a.change_id)).await;
    write(client, &b, "src/shared.rs", "b\n").await;
    assert!(
        pairs(&inbox(client, &repo.id).await).is_empty(),
        "a stack names itself no pair"
    );
    let c = create(client, &repo.id, "agent-c", None).await;
    write(client, &c, "src/shared.rs", "c\n").await;
    let grown = pairs(&inbox(client, &repo.id).await)
        .iter()
        .map(|item| item.key.clone())
        .collect::<BTreeSet<_>>();
    assert!(grown.contains(&key_of(&repo.id, &a.id, &c.id)), "{grown:?}");
    // A's own change lands on trunk; the A-C pair clears at once.
    point_main(&repo.root, &inspected(client, &a).await.commit_id);
    let after = inbox(client, &repo.id).await;
    assert!(
        !pairs(&after)
            .iter()
            .any(|item| item.key == key_of(&repo.id, &a.id, &c.id)),
        "{after:?}"
    );
    daemon.stop().await;
}

// 13
#[tokio::test(flavor = "multi_thread")]
async fn it_clears_when_a_change_stops_changing_the_file_and_returns_with_its_key() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a", None).await;
    let b = create(client, &repo.id, "agent-b", None).await;
    write(client, &a, "src/shared.rs", "a\n").await;
    write(client, &b, "src/shared.rs", "b\n").await;
    let key = key_of(&repo.id, &a.id, &b.id);
    let first = pairs(&inbox(client, &repo.id).await)
        .iter()
        .map(|item| item.key.clone())
        .collect::<BTreeSet<_>>();
    assert_eq!(first, BTreeSet::from([key.clone()]));

    remove(client, &b, "src/shared.rs").await;
    assert!(pairs(&inbox(client, &repo.id).await).is_empty(), "it ended");
    write(client, &b, "src/shared.rs", "again\n").await;
    let again = pairs(&inbox(client, &repo.id).await)
        .iter()
        .map(|item| item.key.clone())
        .collect::<BTreeSet<_>>();
    assert_eq!(again, BTreeSet::from([key]), "the same key, one item");
    daemon.stop().await;
}

// 14
#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_with_many_overlaps_is_only_pairs() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let w = create(client, &repo.id, "agent-w", None).await;
    write(client, &w, "shared.txt", "w\n").await;
    for n in 0..11 {
        let other = create(client, &repo.id, &format!("agent-{n}"), None).await;
        write(client, &other, "shared.txt", &format!("{n}\n")).await;
    }
    let section = inbox(client, &repo.id).await;
    let items = pairs(&section);
    assert_eq!(items.len(), MAX_PAIRS, "at most 20 pairs");
    for item in &items {
        let (first, second) = pair_ids(&item.key);
        assert_eq!(first.len(), 16, "{}", item.key);
        assert_eq!(second.len(), 16, "{}", item.key);
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()), "{}", item.key);
        assert!(
            second.chars().all(|c| c.is_ascii_hexdigit()),
            "{}",
            item.key
        );
        assert_ne!(first, second, "{}", item.key);
    }

    // The longest-standing of the pairs the map forms: by the newer side's
    // creation, ties by key. A workspace's overlap list is cut at 10, so
    // the map forms fewer than every pair of the twelve.
    let found = client
        .get_workspace_map(GetWorkspaceMapRequest {
            repo: repo.id.clone(),
            ..GetWorkspaceMapRequest::default()
        })
        .await
        .unwrap();
    let listed = client
        .list_workspaces(ListWorkspacesRequest {
            repo: repo.id.clone(),
            states: vec![v1::WorkspaceState::Active.into()],
            ..ListWorkspacesRequest::default()
        })
        .await
        .unwrap();
    let created: HashMap<&str, i64> = listed
        .iter()
        .map(|workspace| {
            let at = workspace.created_at.as_ref().unwrap();
            (
                workspace.id.as_str(),
                at.seconds * 1_000 + i64::from(at.nanos / 1_000_000),
            )
        })
        .collect();
    let mut expected: Vec<(i64, String)> = map_pairs(&found)
        .into_iter()
        .map(|(first, second)| {
            let since = created[first.as_str()].max(created[second.as_str()]);
            (since, key_of(&repo.id, &first, &second))
        })
        .collect();
    expected.sort();
    let wanted: BTreeSet<String> = expected
        .into_iter()
        .take(MAX_PAIRS)
        .map(|(_, key)| key)
        .collect();
    let got: BTreeSet<String> = items.iter().map(|item| item.key.clone()).collect();
    assert_eq!(got, wanted);
    daemon.stop().await;
}

// 15
#[tokio::test(flavor = "multi_thread")]
async fn one_workspace_reads_no_pairs() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a", None).await;
    write(client, &a, "shared.txt", "a\n").await;
    let state = daemon.handle.state();
    let before = state.map_pair_reads.load(Ordering::Relaxed);
    assert_eq!(pairs(&inbox(client, &repo.id).await).len(), 0);
    assert_eq!(
        state.map_pair_reads.load(Ordering::Relaxed),
        before,
        "one active workspace reads no head"
    );
    let b = create(client, &repo.id, "agent-b", None).await;
    write(client, &b, "shared.txt", "b\n").await;
    let reads = state.map_pair_reads.load(Ordering::Relaxed);
    assert_eq!(pairs(&inbox(client, &repo.id).await).len(), 1);
    assert!(
        state.map_pair_reads.load(Ordering::Relaxed) > reads,
        "two active workspaces read the head"
    );
    daemon.stop().await;
}

// 16
#[tokio::test(flavor = "multi_thread")]
async fn no_write() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let mut watched = client
        .watch_inbox(WatchInboxRequest {
            repos: vec![repo.id.clone()],
        })
        .await
        .unwrap();
    let mut synced = false;
    while !synced {
        let frame = tokio::time::timeout(Duration::from_secs(30), watched.message())
            .await
            .expect("a frame")
            .unwrap()
            .expect("the stream is open");
        synced = frame.synced;
    }
    let before = raises(&daemon);

    let a = create(client, &repo.id, "agent-a", None).await;
    let b = create(client, &repo.id, "agent-b", None).await;
    write(client, &a, "src/shared.rs", "a\n").await;
    write(client, &b, "src/shared.rs", "b\n").await;
    let key = key_of(&repo.id, &a.id, &b.id);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut entered = false;
    while !entered {
        assert!(Instant::now() < deadline, "the pair never entered");
        let frame = tokio::time::timeout(Duration::from_secs(30), watched.message())
            .await
            .expect("a frame")
            .unwrap()
            .expect("the stream is open");
        entered = frame
            .sections
            .iter()
            .flat_map(|section| &section.items)
            .any(|item| item.key == key);
    }
    assert_eq!(raises(&daemon), before, "a pair writes no ledger row");

    remove(client, &b, "src/shared.rs").await;
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut left = false;
    while !left {
        assert!(Instant::now() < deadline, "the pair never left");
        let frame = tokio::time::timeout(Duration::from_secs(30), watched.message())
            .await
            .expect("a frame")
            .unwrap()
            .expect("the stream is open");
        left = frame
            .sections
            .iter()
            .any(|section| section.left.contains(&key));
    }
    assert_eq!(
        raises(&daemon),
        before,
        "the pair leaving writes none either"
    );
    assert_eq!(pairs(&inbox(client, &repo.id).await).len(), 0);
    daemon.stop().await;
}
