//! What one repository's overlap read costs at fleet size (#515): the work
//! `GetWorkspaceMap` does for every active workspace, and so what an inbox
//! read would spend without the per-read commit memo.
//!
//! `#[ignore]`d; run it with
//! `REEF_OVERLAP_COST=50,100,200 cargo nextest run --release -p reef-daemon --features testing --test overlap_cost --run-ignored all --no-capture`.
//! Each size is that many active workspaces, in two scenes: "shared", where
//! every workspace writes `shared.txt`, so every pair overlaps, and "apart",
//! where each writes its own file under `own/`. It prints one JSON line per
//! size and scene. The `inbox_*` columns are nine `GetInbox` reads of the
//! same repository, which run the same overlap job once per read.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a measurement; a panic is the failure report"
)]

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use reef_api::v1::{
    CreateWorkspaceRequest, GetInboxRequest, GetWorkspaceMapRequest, GetWorkspaceMapResponse,
    Workspace,
};
use reef_daemon::client::Client;
use reef_daemon::config::Config;
use reef_daemon::testing::{SyntheticRepo, TestDaemon, no_automatic_snapshots, test_settings};
use reef_testing::synth::Preset;

async fn fixture() -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
        quiet_watcher(config);
    })
    .await;
    init_main(&repo.root);
    (daemon, repo)
}

/// The test snapshots by hand; the watcher only adds work between reads.
fn quiet_watcher(config: &mut Config) {
    config.file.watcher.notify_attach_background = false;
}

/// Points `main` at the head's tree as an empty commit written two hours
/// ago, as `tests/workspace_map.rs` does: a synthetic repository starts with
/// no bookmark, and a trunk written just now would have landed in the map's
/// hour.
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

async fn create(client: &Client, repo: &str, owner: &str) -> Workspace {
    client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.to_owned(),
            owner: owner.to_owned(),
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

async fn map(client: &Client, repo: &str) -> GetWorkspaceMapResponse {
    client
        .get_workspace_map(GetWorkspaceMapRequest {
            repo: repo.to_owned(),
            path: String::new(),
        })
        .await
        .unwrap()
}

/// Nine `GetInbox` reads of `repo`, sorted: the wait on an inbox read that
/// runs the same overlap job as the map.
async fn inbox(client: &Client, repo: &str) -> Vec<f64> {
    let request = GetInboxRequest {
        repos: vec![repo.to_owned()],
        ..GetInboxRequest::default()
    };
    let mut times = Vec::with_capacity(9);
    for _ in 0..9 {
        let start = Instant::now();
        client.get_inbox(request.clone()).await.unwrap();
        times.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    times.sort_by(f64::total_cmp);
    times
}

/// The distinct pairs in `found`: `{W, P}` with `P` an active, listed
/// overlap of `W`, in either direction.
fn pairs(found: &GetWorkspaceMapResponse) -> BTreeSet<(String, String)> {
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
            let (first, second) = if workspace.workspace_id <= overlap.workspace_id {
                (workspace.workspace_id.clone(), overlap.workspace_id.clone())
            } else {
                (overlap.workspace_id.clone(), workspace.workspace_id.clone())
            };
            pairs.insert((first, second));
        }
    }
    pairs
}

/// One scene's fleet, grown to each size in turn and read once for each;
/// one JSON line a size.
async fn measure(scene: &str, sizes: &[usize]) -> Vec<String> {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let mut lines = Vec::new();
    let mut workspaces: Vec<Workspace> = Vec::new();
    for &size in sizes {
        while workspaces.len() < size {
            let n = workspaces.len();
            let workspace = create(client, &repo.id, &format!("agent-{n}")).await;
            let (file, text) = if scene == "shared" {
                ("shared.txt".to_owned(), format!("{n}\n"))
            } else {
                (format!("own/{n}.txt"), format!("{n}\n"))
            };
            write(client, &workspace, &file, &text).await;
            workspaces.push(workspace);
        }
        // One cold read, then nine warm ones.
        let start = Instant::now();
        let cold = map(client, &repo.id).await;
        let cold_ms = start.elapsed().as_secs_f64() * 1000.0;
        let mut times = Vec::with_capacity(9);
        for _ in 0..9 {
            let start = Instant::now();
            map(client, &repo.id).await;
            times.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        times.sort_by(f64::total_cmp);
        let inbox = inbox(client, &repo.id).await;
        lines.push(format!(
            "{{\"scene\":\"{scene}\",\"workspaces\":{size},\"pairs\":{},\"map_cold_ms\":{cold_ms:.1},\"map_median_ms\":{:.1},\"map_min_ms\":{:.1},\"map_max_ms\":{:.1},\"inbox_median_ms\":{:.1},\"inbox_min_ms\":{:.1},\"inbox_max_ms\":{:.1}}}",
            pairs(&cold).len(),
            times[4],
            times[0],
            times[8],
            inbox[4],
            inbox[0],
            inbox[8],
        ));
    }
    daemon.stop().await;
    lines
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement: REEF_OVERLAP_COST=<sizes> and --run-ignored"]
async fn overlap_read_cost() {
    let Ok(sizes) = std::env::var("REEF_OVERLAP_COST") else {
        return;
    };
    let sizes: Vec<usize> = sizes
        .split(',')
        .map(|n| n.trim().parse().unwrap())
        .collect();
    for scene in ["shared", "apart"] {
        for line in measure(scene, &sizes).await {
            println!("{line}");
        }
    }
}
