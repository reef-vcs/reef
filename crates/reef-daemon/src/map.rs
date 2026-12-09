//! Where a repository's active workspaces are (R3.36, ADR 0113): their
//! changed paths as areas and their overlaps, from one view.

use std::time::SystemTime;

use crate::model::WorkspaceId;

/// Areas listed per workspace at most (R3.36).
pub(crate) const MAX_AREAS: usize = 100;
/// Workspaces listed at most (R3.36).
pub(crate) const MAX_MAP_WORKSPACES: usize = 200;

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

/// The order the map lists workspaces in, so one rule decides it for every
/// list it builds.
trait Newest {
    /// When the workspace's working copy was last written.
    fn written_at(&self) -> SystemTime;
    /// Its id, which breaks an equal-time tie.
    fn workspace_id(&self) -> WorkspaceId;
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
}
