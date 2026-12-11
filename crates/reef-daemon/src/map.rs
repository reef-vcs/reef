//! Where a repository's active workspaces are (R3.36, ADR 0113): their
//! changed paths as areas and their overlaps, from one view, with the paths
//! trunk changed in the last hour. Never snapshot: a workspace is as of its
//! last recorded snapshot. One read's overlap pass loads each commit once
//! (#515).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reef_api::v1;
use reef_lib::jj::diff;
use reef_lib::jj::oplog::op_id_of;
use reef_lib::jj::overlap::{self, ChangedPaths, Commits, Found, MAX_CHANGED_PATHS, OverlapError};
use reef_lib::jj::revset::{self, RevsetScope};
use reef_lib::jj::{self, CommitIdHex, ReadonlyRepo};
use tonic::Status;

use crate::daemon::AppState;
use crate::error::status;
use crate::model::{RepoId, WorkspaceId, WorkspaceRecord};
use crate::overlap::{active, find_with, messages_all};
use crate::read::Stop;
use crate::service::convert::system_timestamp;
use crate::service::reading::Target;

/// Areas listed per workspace at most (R3.36).
pub(crate) const MAX_AREAS: usize = 100;
/// Workspaces listed at most (R3.36).
pub(crate) const MAX_MAP_WORKSPACES: usize = 200;
/// How far back the map's landed paths reach (R3.36).
pub(crate) const LANDED_WINDOW: Duration = Duration::from_hours(1);
/// Trunk commits the landed walk reads at most.
pub(crate) const MAX_LANDED_COMMITS: usize = 200;

/// `paths` (in jj's path order, every one under `dir`) as at most `max`
/// areas, in that order with consecutive equal areas merged: each path
/// itself when there are at most `max`; else the deepest depth below `dir`
/// at which at most `max` areas remain, where a path with more components
/// below `dir` than the depth becomes its directory at that depth
/// (`dir` + its first `depth` components + `/`) and a shorter one stays
/// itself; at depth 0, one area, `dir` with a trailing `/` (`/` for the
/// root). `dir` is empty or ends in `/`.
pub(crate) fn areas(paths: &[&str], dir: &str, max: usize) -> Vec<(String, u32)> {
    if paths.is_empty() {
        return Vec::new();
    }
    let deepest = paths
        .iter()
        .map(|path| components_below(path, dir))
        .max()
        .unwrap_or(0);
    for depth in (1..=deepest).rev() {
        let rolled = roll_up(paths, dir, depth);
        if rolled.len() <= max {
            return rolled;
        }
    }
    vec![(
        format!("{}/", dir.trim_end_matches('/')),
        u32::try_from(paths.len()).unwrap_or(u32::MAX),
    )]
}

/// How many path components `path` has below `dir`, which is a prefix of it.
fn components_below(path: &str, dir: &str) -> usize {
    path.strip_prefix(dir).unwrap_or(path).split('/').count()
}

/// `paths` rolled up to `depth` components below `dir`, consecutive equal
/// areas merged with their files summed.
fn roll_up(paths: &[&str], dir: &str, depth: usize) -> Vec<(String, u32)> {
    let mut areas: Vec<(String, u32)> = Vec::new();
    for path in paths {
        let relative = path.strip_prefix(dir).unwrap_or(path);
        let area = if relative.split('/').count() > depth {
            let mut area = String::with_capacity(dir.len() + relative.len());
            area.push_str(dir);
            area.push_str(
                &relative
                    .split('/')
                    .take(depth)
                    .collect::<Vec<_>>()
                    .join("/"),
            );
            area.push('/');
            area
        } else {
            (*path).to_owned()
        };
        match areas.last_mut() {
            Some((last, files)) if *last == area => *files += 1,
            _ => areas.push((area, 1)),
        }
    }
    areas
}

/// The areas as messages.
fn area_messages(areas: Vec<(String, u32)>) -> Vec<v1::MapArea> {
    areas
        .into_iter()
        .map(|(path, files)| v1::MapArea { path, files })
        .collect()
}

/// `paths` that `dir` holds by whole components: all of them for the whole
/// tree.
fn under<'a>(paths: impl Iterator<Item = &'a str>, dir: Option<&str>) -> Vec<&'a str> {
    match dir {
        None => paths.collect(),
        Some(dir) => paths
            .filter(|path| {
                *path == dir
                    || path
                        .strip_prefix(dir)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
            .collect(),
    }
}

/// [`under`] over a commit's changed paths.
fn under_paths<'a>(paths: &'a ChangedPaths, dir: Option<&str>) -> Vec<&'a str> {
    under(
        paths
            .paths()
            .iter()
            .map(|path| path.as_internal_file_string()),
        dir,
    )
}

/// One active workspace read for the map, before its areas and overlaps.
struct Listed {
    record: WorkspaceRecord,
    change_id: String,
    commit_id: String,
    written_at: SystemTime,
    paths: Arc<ChangedPaths>,
}

/// The order the map lists workspaces in, so one rule decides it for every
/// list it builds.
trait Newest {
    /// When the workspace's working copy was last written.
    fn written_at(&self) -> SystemTime;
    /// Its id, which breaks an equal-time tie.
    fn workspace_id(&self) -> WorkspaceId;
}

impl Newest for Listed {
    fn written_at(&self) -> SystemTime {
        self.written_at
    }

    fn workspace_id(&self) -> WorkspaceId {
        self.record.id
    }
}

/// `entries` newest `written_at` first, ties by workspace id, the first
/// `cap` of them, and how many there were.
fn order_and_cap<T: Newest>(mut entries: Vec<T>, cap: usize) -> (Vec<T>, usize) {
    let count = entries.len();
    entries.sort_by(|a, b| {
        b.written_at()
            .cmp(&a.written_at())
            .then_with(|| a.workspace_id().cmp(&b.workspace_id()))
    });
    entries.truncate(cap);
    (entries, count)
}

/// What trunk landed since `since`: the paths trunk's tree changes against
/// the tree of its newest commit written before `since` (the base), at most
/// [`MAX_CHANGED_PATHS`], how many trunk commits were written since, and
/// whether the walk stopped at `max_commits` (the base is then the last
/// commit read's first parent).
pub(crate) struct Landed {
    /// The paths, in path order.
    pub paths: Arc<Vec<String>>,
    /// Trunk commits written since.
    pub commits: usize,
    /// The walk stopped at `max_commits`.
    pub cut: bool,
}

impl Landed {
    /// The answer a stopped read gives: nothing, since its response is
    /// discarded.
    fn stopped() -> Landed {
        Landed {
            paths: Arc::new(Vec::new()),
            commits: 0,
            cut: false,
        }
    }
}

/// One repository's last landed answer (R3.36).
#[derive(Debug)]
struct CachedLanded {
    /// The trunk commit it was diffed to.
    trunk: CommitIdHex,
    /// The base commit it was diffed from.
    base: CommitIdHex,
    /// The paths between them, in path order.
    paths: Arc<Vec<String>>,
}

/// The last landed answer per repository (R3.36): the trunk and base commit
/// it was diffed between and its paths. Both commit ids are immutable, so an
/// entry never goes stale and is only replaced; at most one entry per
/// registered repository.
#[derive(Debug, Default)]
pub struct LandedCache {
    inner: Mutex<HashMap<RepoId, CachedLanded>>,
    #[cfg(any(test, feature = "testing"))]
    hits: std::sync::atomic::AtomicU64,
}

impl LandedCache {
    /// The cached paths for `trunk` and `base` in `repo`, counting a hit.
    fn get(
        &self,
        repo: RepoId,
        trunk: &CommitIdHex,
        base: &CommitIdHex,
    ) -> Option<Arc<Vec<String>>> {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let held = inner.get(&repo)?;
        if held.trunk != *trunk || held.base != *base {
            return None;
        }
        #[cfg(any(test, feature = "testing"))]
        self.hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(Arc::clone(&held.paths))
    }

    fn put(&self, repo: RepoId, trunk: &CommitIdHex, base: &CommitIdHex, paths: Arc<Vec<String>>) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                repo,
                CachedLanded {
                    trunk: trunk.clone(),
                    base: base.clone(),
                    paths,
                },
            );
    }

    /// Answers this cache gave without a tree diff, since the daemon
    /// started.
    #[cfg(any(test, feature = "testing"))]
    pub fn hits(&self) -> u64 {
        self.hits.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// What trunk landed since `since`: one walk of its first-parent chain and,
/// only when `trunk` or the base moved since the last answer, one tree diff,
/// cached per repository. `should_stop` is checked between commit loads and
/// before the diff, so a dropped RPC runs neither past one commit.
pub(crate) async fn landed(
    repo: &ReadonlyRepo,
    repo_id: RepoId,
    trunk: &CommitIdHex,
    since: SystemTime,
    max_commits: usize,
    cache: &LandedCache,
    should_stop: &dyn Fn() -> bool,
) -> Result<Landed, OverlapError> {
    let Some(walked) = overlap::trunk_since(repo, trunk, since, max_commits, should_stop).await?
    else {
        return Ok(Landed::stopped());
    };
    let paths = if let Some(paths) = cache.get(repo_id, trunk, &walked.base) {
        paths
    } else {
        if should_stop() {
            return Ok(Landed::stopped());
        }
        let paths = if walked.commits == 0 {
            Arc::new(Vec::new())
        } else {
            Arc::new(diff::changed_paths(repo, &walked.base, trunk, MAX_CHANGED_PATHS).await?)
        };
        cache.put(repo_id, trunk, &walked.base, Arc::clone(&paths));
        paths
    };
    Ok(Landed {
        paths,
        commits: walked.commits,
        cut: walked.cut,
    })
}

/// The map at `target`'s head, over one job on the read pool: steps 2 to 9
/// of ADR 0113.
pub(crate) async fn read(
    state: &Arc<AppState>,
    target: &Target,
    dir: Option<String>,
) -> Result<v1::GetWorkspaceMapResponse, Status> {
    let head = state.reads.current(&target.handle).await.map_err(status)?;
    let (stop, _guard) = state.reads.stop();
    let job_state = Arc::clone(state);
    let repo_id = target.repo.id;
    let root = target.repo.root.clone();
    let user_email = target.user_email.clone();
    state
        .reads
        .run(&target.handle, move || async move {
            compose(job_state, repo_id, root, user_email, dir, head, stop).await
        })
        .await
        .map_err(status)
}

/// [`read`]'s body, inside the read job: best effort throughout, so a
/// workspace whose paths or overlaps cannot be read is left out or listed
/// without them, never failing the read.
async fn compose(
    state: Arc<AppState>,
    repo_id: RepoId,
    root: PathBuf,
    user_email: String,
    dir: Option<String>,
    head: Arc<ReadonlyRepo>,
    stop: Stop,
) -> v1::GetWorkspaceMapResponse {
    let dir = dir.as_deref();
    let since = SystemTime::now()
        .checked_sub(LANDED_WINDOW)
        .unwrap_or(UNIX_EPOCH);
    let active = active(&state, repo_id);
    let live: HashSet<WorkspaceId> = active.iter().map(|row| row.id).collect();
    let listed = listed(&state, &head, &active, dir, &stop).await;
    let (listed, workspace_count) = order_and_cap(listed, MAX_MAP_WORKSPACES);
    let messages = overlap_messages(
        &state,
        &head,
        repo_id,
        &listed,
        &live,
        &active,
        &root,
        &user_email,
        &stop,
    )
    .await;
    let prefix = dir.map(|dir| format!("{dir}/")).unwrap_or_default();
    let workspaces = listed
        .into_iter()
        .zip(messages)
        .map(|(entry, (overlaps, overlap_count))| {
            mapped(entry, dir, &prefix, overlaps, overlap_count)
        })
        .collect();
    let trunk = trunk_of(&head, repo_id).await;
    let (landed, landed_commit_count, landed_cut) =
        landed_messages(&state, &head, repo_id, trunk.as_ref(), since, dir, &stop).await;
    v1::GetWorkspaceMapResponse {
        repo_id: repo_id.as_hex(),
        at_operation: op_id_of(&head).to_string(),
        trunk_commit_id: trunk
            .map(|trunk| trunk.commit_id.to_string())
            .unwrap_or_default(),
        path: dir.unwrap_or_default().to_owned(),
        workspaces,
        workspace_count: u32::try_from(workspace_count).unwrap_or(u32::MAX),
        landed,
        landed_commit_count,
        landed_since: Some(system_timestamp(since)),
        landed_cut,
    }
}

/// The active workspaces whose change changes a path under `dir`, before the
/// cap; one whose working copy the view does not hold, or whose paths cannot
/// be read, is left out.
async fn listed(
    state: &AppState,
    head: &ReadonlyRepo,
    active: &[WorkspaceRecord],
    dir: Option<&str>,
    stop: &Stop,
) -> Vec<Listed> {
    let mut listed: Vec<Listed> = Vec::new();
    for record in active {
        if stop.requested() {
            break;
        }
        let name = record.id.jj_workspace_name();
        let Some(commit) = jj::view_wc_commit(head, &name) else {
            continue;
        };
        let found = match state.overlaps.working_copy(head, &commit).await {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!(workspace = %record.id, error = %reef_lib::error::ErrorChain(&error), "cannot read a workspace's changed paths for the map");
                continue;
            }
        };
        if under_paths(&found.paths, dir).is_empty() {
            continue;
        }
        listed.push(Listed {
            record: record.clone(),
            change_id: found.change_id.to_string(),
            commit_id: commit.to_string(),
            written_at: found.written_at,
            paths: found.paths,
        });
    }
    listed
}

/// Every listed workspace's overlaps, from one active set and one query for
/// the workspaces on their overlapping changes.
#[expect(
    clippy::too_many_arguments,
    reason = "what one read of the map carries: the view and its live set"
)]
async fn overlap_messages(
    state: &AppState,
    head: &ReadonlyRepo,
    repo_id: RepoId,
    listed: &[Listed],
    live: &HashSet<WorkspaceId>,
    active: &[WorkspaceRecord],
    root: &std::path::Path,
    user_email: &str,
    stop: &Stop,
) -> Vec<(Vec<v1::Overlap>, u32)> {
    let commits = Commits::default();
    let mut founds: Vec<Found> = Vec::with_capacity(listed.len());
    for entry in listed {
        if stop.requested() {
            founds.push(Found::default());
            continue;
        }
        let name = entry.record.id.jj_workspace_name();
        let scope = RevsetScope {
            workspace: Some(&name),
            user_email,
            root,
        };
        founds.push(find_with(state, head, &scope, live, &commits, &|| stop.requested()).await);
    }
    messages_all(state, repo_id, founds, active)
}

/// One listed workspace as the map's message: its areas under `dir`, its
/// paths, and its overlaps.
fn mapped(
    entry: Listed,
    dir: Option<&str>,
    prefix: &str,
    overlaps: Vec<v1::Overlap>,
    overlap_count: u32,
) -> v1::MappedWorkspace {
    let under = under_paths(&entry.paths, dir);
    v1::MappedWorkspace {
        workspace_id: entry.record.id.as_hex(),
        owner: entry.record.owner,
        purpose: entry.record.purpose,
        change_id: entry.change_id,
        commit_id: entry.commit_id,
        written_at: Some(system_timestamp(entry.written_at)),
        areas: area_messages(areas(&under, prefix, MAX_AREAS)),
        path_count: u32::try_from(under.len()).unwrap_or(u32::MAX),
        paths_cut: entry.paths.cut(),
        overlaps,
        overlap_count,
    }
}

/// `trunk()` in `head`; none when it cannot be read or the repository has
/// none.
async fn trunk_of(head: &ReadonlyRepo, repo_id: RepoId) -> Option<revset::Trunk> {
    revset::landed_trunk(head)
        .await
        .inspect_err(|error| {
            tracing::warn!(repo = %repo_id, error = %reef_lib::error::ErrorChain(error), "cannot read trunk for the map's landed paths");
        })
        .ok()
        .flatten()
}

/// Steps 8 and 9: the paths trunk changed in the hour under `dir`, as areas,
/// how many trunk commits were written since, and whether the walk was cut.
async fn landed_messages(
    state: &AppState,
    head: &ReadonlyRepo,
    repo_id: RepoId,
    trunk: Option<&revset::Trunk>,
    since: SystemTime,
    dir: Option<&str>,
    stop: &Stop,
) -> (Vec<v1::MapArea>, u32, bool) {
    let Some(trunk) = trunk else {
        return (Vec::new(), 0, false);
    };
    match landed(
        head,
        repo_id,
        &trunk.commit_id,
        since,
        MAX_LANDED_COMMITS,
        &state.map_landed,
        &|| stop.requested(),
    )
    .await
    {
        Ok(found) => {
            let prefix = dir.map(|dir| format!("{dir}/")).unwrap_or_default();
            let under = under(found.paths.iter().map(String::as_str), dir);
            (
                area_messages(areas(&under, &prefix, MAX_AREAS)),
                u32::try_from(found.commits).unwrap_or(u32::MAX),
                found.cut,
            )
        }
        Err(error) => {
            tracing::warn!(repo = %repo_id, error = %reef_lib::error::ErrorChain(&error), "cannot read the paths trunk landed for the map");
            (Vec::new(), 0, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    struct Entry {
        written_at: SystemTime,
        id: WorkspaceId,
    }

    impl Newest for Entry {
        fn written_at(&self) -> SystemTime {
            self.written_at
        }

        fn workspace_id(&self) -> WorkspaceId {
            self.id
        }
    }

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn id(text: &str) -> WorkspaceId {
        text.parse().unwrap()
    }

    fn list(areas: &[(String, u32)]) -> Vec<(&str, u32)> {
        areas
            .iter()
            .map(|(path, files)| (path.as_str(), *files))
            .collect()
    }

    #[test]
    fn order_and_cap_keeps_the_newest_and_counts_all() {
        let entries = vec![
            Entry {
                written_at: at(10),
                id: id("0000000000000001"),
            },
            Entry {
                written_at: at(30),
                id: id("0000000000000002"),
            },
            Entry {
                written_at: at(20),
                id: id("0000000000000003"),
            },
        ];
        let (kept, count) = order_and_cap(entries, 2);
        assert_eq!(count, 3);
        assert_eq!(
            kept.iter()
                .map(|entry| entry.id.to_string())
                .collect::<Vec<_>>(),
            ["0000000000000002", "0000000000000003"]
        );
    }

    #[test]
    fn order_and_cap_orders_equal_times_by_id() {
        let entries = vec![
            Entry {
                written_at: at(30),
                id: id("0000000000000003"),
            },
            Entry {
                written_at: at(30),
                id: id("0000000000000002"),
            },
        ];
        let (kept, _) = order_and_cap(entries, 2);
        assert_eq!(
            kept.iter()
                .map(|entry| entry.id.to_string())
                .collect::<Vec<_>>(),
            ["0000000000000002", "0000000000000003"]
        );
    }

    #[test]
    fn areas_keep_every_path_under_the_bound() {
        let paths = ["a/b/c.rs", "a/b/d.rs", "a/e.rs"];
        assert_eq!(
            list(&areas(&paths, "", 100)),
            [("a/b/c.rs", 1), ("a/b/d.rs", 1), ("a/e.rs", 1)]
        );
    }

    #[test]
    fn areas_roll_up_to_the_deepest_depth_that_fits() {
        let paths = ["a/b/c.rs", "a/b/d.rs", "a/e.rs", "f.rs"];
        assert_eq!(
            list(&areas(&paths, "", 3)),
            [("a/b/", 2), ("a/e.rs", 1), ("f.rs", 1)]
        );
        assert_eq!(list(&areas(&paths, "", 2)), [("a/", 3), ("f.rs", 1)]);
        assert_eq!(list(&areas(&paths, "", 1)), [("/", 4)]);
        assert_eq!(
            list(&areas(&["a/b/c.rs", "a/b/d.rs", "a/e.rs"], "a/", 1)),
            [("a/", 3)]
        );
    }

    #[test]
    fn areas_keep_jj_component_order_and_merge_equal_areas() {
        // `a/b` sorts before `a.rs` by component, not as strings.
        assert_eq!(
            list(&areas(&["a/b/x.rs", "a/b/y.rs", "a.rs"], "", 2)),
            [("a/b/", 2), ("a.rs", 1)]
        );
        assert_eq!(
            list(&areas(&["a/b/x", "a/b/y", "a/b/z", "c"], "", 2)),
            [("a/b/", 3), ("c", 1)]
        );
    }

    /// The repository at `root`, loaded at its head with jj-lib.
    fn load(root: &std::path::Path) -> Arc<ReadonlyRepo> {
        use jj_lib::default_backend_factories::{
            default_backend_factories, default_working_copy_factories,
        };
        let settings = crate::testing::test_settings();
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

    /// A commit on `parent` writing `file`, and `main` moved to it; its id.
    fn commit_on(root: &std::path::Path, parent: &str, file: &str) -> String {
        use jj_lib::backend::{CommitId, CopyId, TreeValue};
        use jj_lib::object_id::ObjectId as _;
        use jj_lib::op_store::RefTarget;
        use jj_lib::ref_name::RefName;
        use jj_lib::repo::Repo as _;

        let repo = load(root);
        let mut tx = repo.start_transaction();
        let store = tx.repo().store().clone();
        let parent =
            pollster::block_on(store.get_commit_async(&CommitId::try_from_hex(parent).unwrap()))
                .unwrap();
        let path = jj_lib::repo_path::RepoPathBuf::from_internal_string(file).unwrap();
        let mut builder = jj_lib::merged_tree_builder::MergedTreeBuilder::new(parent.tree());
        let id = pollster::block_on(store.write_file(&path, &mut b"x\n".as_slice())).unwrap();
        builder.set_or_remove(
            path,
            Some(TreeValue::File {
                id,
                executable: false,
                copy_id: CopyId::placeholder(),
            }),
        );
        let tree = pollster::block_on(builder.write_tree()).unwrap();
        let built = pollster::block_on(
            tx.repo_mut()
                .new_commit(vec![parent.id().clone()], tree)
                .set_description("landed")
                .write(),
        )
        .unwrap();
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(built.id().clone()));
        pollster::block_on(tx.commit("landed")).unwrap();
        built.id().hex()
    }

    /// Points `main` at the head: the synthetic repository has no bookmark.
    fn point_main(root: &std::path::Path) -> String {
        use jj_lib::object_id::ObjectId as _;
        use jj_lib::op_store::RefTarget;
        use jj_lib::ref_name::RefName;

        let repo = load(root);
        let head = repo
            .view()
            .get_wc_commit_id(jj_lib::ref_name::WorkspaceName::DEFAULT)
            .unwrap()
            .clone();
        let mut tx = repo.start_transaction();
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(head.clone()));
        pollster::block_on(tx.commit("main")).unwrap();
        head.hex()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn landed_walk_caps() {
        use crate::testing::TestDaemon;
        use reef_testing::synth::Preset;

        let (_daemon, synthetic) = TestDaemon::with_synthetic_repo(Preset::Small).await;
        let root = synthetic.root.as_path();
        let mut base = point_main(root);
        let mut ids = Vec::new();
        for number in 0..5 {
            base = commit_on(root, &base, &format!("f{number}.rs"));
            ids.push(base.clone());
        }

        let repo = load(root);
        let trunk = revset::landed_trunk(&repo).await.unwrap().unwrap();
        assert_eq!(trunk.commit_id.to_string(), ids[4]);
        let cache = LandedCache::default();
        let repo_id = RepoId::generate();
        let since = SystemTime::now().checked_sub(LANDED_WINDOW).unwrap();
        let found = landed(&repo, repo_id, &trunk.commit_id, since, 3, &cache, &|| {
            false
        })
        .await
        .unwrap();
        assert_eq!(found.commits, 3);
        assert!(found.cut);
        // The base is the third newest commit's first parent: the second.
        assert_eq!(
            *found.paths,
            ["f2.rs".to_owned(), "f3.rs".to_owned(), "f4.rs".to_owned()]
        );
        assert_eq!(cache.hits(), 0);
        // The same trunk and base answer without a diff, and count the hit.
        let again = landed(&repo, repo_id, &trunk.commit_id, since, 3, &cache, &|| {
            false
        })
        .await
        .unwrap();
        assert_eq!(*again.paths, *found.paths);
        assert_eq!(cache.hits(), 1);
        // A dropped read stops before a commit load and diffed nothing.
        let stopped = LandedCache::default();
        let none = landed(
            &repo,
            repo_id,
            &trunk.commit_id,
            since,
            3,
            &stopped,
            &|| true,
        )
        .await
        .unwrap();
        assert_eq!(none.commits, 0);
        assert_eq!(none.paths.len(), 0);
        assert_eq!(stopped.hits(), 0);
    }
}
