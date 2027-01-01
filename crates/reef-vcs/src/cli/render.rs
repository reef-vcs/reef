//! Text forms of the [`reef_client::json`] types, so each command's
//! `run` stays a call and an [`Out`](super::Out) method.

use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reef_client::json::{
    BaseMove, Created, GcReport, Inspected, Lease, Moved, MovedWorkspace, Overlap, Registration,
    Repository, Status, Store, Workspace,
};

use serde::Serialize;

use super::out::{TextRender, TextRow, block, shell_line};

/// An id in these lines: the first 12 characters, as the other text forms
/// show ids.
fn short(id: &str) -> String {
    id.chars().take(12).collect()
}

/// Owners and other free text are cut to this many characters in tables.
const NAME_WIDTH: usize = 40;
/// Change ids are shown by this many characters of their reverse hex.
const CHANGE_WIDTH: usize = 8;
/// Operation ids are shown by this many characters, as `jj op log` does.
const OP_WIDTH: usize = 12;

fn or_dash(value: Option<&str>) -> String {
    value.unwrap_or("-").to_owned()
}

fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(width - 3).collect();
    cut.push_str("...");
    cut
}

pub(super) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

/// A span as the largest whole unit: `45s`, `12m`, `3h`, `2d`.
pub(super) fn span(ms: i64) -> String {
    let secs = ms.unsigned_abs() / 1000;
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// `12m left`, `expired 3m ago`, `ended (released)`, or `-` without a
/// lease.
pub(super) fn lease_text(lease: Option<&Lease>, now: i64) -> String {
    if let Some(lease) = lease.filter(|lease| lease.state == "ended") {
        return match &lease.end_reason {
            Some(reason) => format!("ended ({reason})"),
            None => "ended".to_owned(),
        };
    }
    match lease.and_then(|lease| lease.expires_at_ms) {
        Some(expires) if expires >= now => format!("{} left", span(expires - now)),
        Some(expires) => format!("expired {} ago", span(now - expires)),
        None => "-".to_owned(),
    }
}

fn short_change(ws: &Workspace) -> String {
    ws.change_id_reverse_hex
        .chars()
        .take(CHANGE_WIDTH)
        .collect()
}

impl TextRow for Repository {
    const HEADER: &'static [&'static str] = &["ID", "ROOT", "COLOCATED", "REGISTERED"];

    fn row(&self) -> Vec<String> {
        vec![
            self.id.clone(),
            self.root.clone(),
            self.colocated.to_string(),
            or_dash(self.registered_at.as_deref()),
        ]
    }
}

impl TextRender for Repository {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        block(
            w,
            &[
                ("id", self.id.clone()),
                ("root", self.root.clone()),
                ("colocated", self.colocated.to_string()),
                ("registered_at", or_dash(self.registered_at.as_deref())),
            ],
        )
    }
}

impl TextRender for Registration {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        self.repository.render(w)
    }
}

impl TextRow for Workspace {
    const HEADER: &'static [&'static str] = &[
        "ID",
        "STATE",
        "CHANGE",
        "FILES",
        "DISK",
        "OWNER",
        "LEASE",
        "BACKEND",
        "ATTENTION",
        "PATH",
    ];

    fn row(&self) -> Vec<String> {
        vec![
            self.id.clone(),
            self.state.clone(),
            short_change(self),
            self.changed_file_count
                .map_or_else(|| "-".to_owned(), |count| count.to_string()),
            disk_cell(self.disk.as_ref()),
            truncate(&self.owner, NAME_WIDTH),
            lease_text(self.lease.as_ref(), now_ms()),
            self.backend.clone(),
            truncate(&or_dash(self.attention.map(|mark| mark.name)), NAME_WIDTH),
            self.path.clone(),
        ]
    }
}

fn workspace_pairs(ws: &Workspace) -> Vec<(&'static str, String)> {
    vec![
        ("id", ws.id.clone()),
        ("repo", ws.repo_id.clone()),
        ("state", ws.state.clone()),
        ("path", ws.path.clone()),
        (
            "change",
            format!("{} ({})", ws.change_id_reverse_hex, ws.change_id),
        ),
        ("commit", ws.commit_id.clone()),
        ("owner", ws.owner.clone()),
        ("purpose", ws.purpose.clone()),
        ("backend", ws.backend.clone()),
        ("watcher", watcher_text(ws)),
        ("divergent", ws.divergent.to_string()),
        ("attention", or_dash(ws.attention.map(|mark| mark.name))),
        ("created_at", or_dash(ws.created_at.as_deref())),
        ("last_snapshot_at", or_dash(ws.last_snapshot_at.as_deref())),
        ("last_snapshot_op", or_dash(ws.last_snapshot_op.as_deref())),
        ("lease", lease_text(ws.lease.as_ref(), now_ms())),
        (
            "lease_expires_at",
            or_dash(ws.lease.as_ref().and_then(|l| l.expires_at.as_deref())),
        ),
        ("stores", stores_text(ws)),
        (
            "provenance",
            ws.provenance.as_ref().map_or_else(
                || "-".to_owned(),
                |session| super::provenance::session_line(session),
            ),
        ),
    ]
}

/// `watchman`, or `watchman (waiting for creates to finish)` while its
/// subscription is deferred (R1.29); `notify (attaching)` while a notify
/// watch attaches in the background (R1.32).
fn watcher_text(ws: &Workspace) -> String {
    match ws.watch_state.as_deref() {
        Some("waiting") => format!("{} (waiting for creates to finish)", ws.watcher),
        Some(state) => format!("{} ({state})", ws.watcher),
        None => ws.watcher.clone(),
    }
}

/// The first ancestor of `mount` below `ws_root` that exists and is not a
/// real directory: a symlink blocks even when it points at a directory, as
/// the daemon's `checked_path` decides (#623). An absent ancestor blocks
/// nothing, and so does a workspace path that is not on this machine.
pub(super) fn blocking_ancestor(ws_root: &Path, mount: &str) -> Option<PathBuf> {
    let parts: Vec<&str> = mount.split('/').collect();
    let (_, ancestors) = parts.split_last()?;
    let mut dir = ws_root.to_path_buf();
    for part in ancestors {
        dir.push(part);
        match std::fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Some(dir),
            Err(_) => return None,
        }
    }
    None
}

/// `deps at vendor/deps (symlink), tools at .tools (bind, lockfile
/// changed)`, then a store-missing workspace's unmounted ones (`web at
/// web/node_modules (not mounted, no build)`, #602; a blocking ancestor
/// named too, #623), or `-`.
fn stores_text(ws: &Workspace) -> String {
    let mounted = ws.stores.iter().map(|store| {
        let changed = if store.verified {
            ""
        } else {
            ", lockfile changed"
        };
        format!(
            "{} at {} ({}{changed})",
            store.name, store.mount, store.mode
        )
    });
    let missing = ws.missing_stores.iter().map(|store| {
        let build = if store.built { "built" } else { "no build" };
        let blocked = blocking_ancestor(Path::new(&ws.path), &store.mount)
            .map_or_else(String::new, |path| {
                format!(", blocked by {}", path.display())
            });
        format!(
            "{} at {} (not mounted, {build}{blocked})",
            store.name, store.mount
        )
    });
    let text = mounted.chain(missing).collect::<Vec<_>>().join(", ");
    if text.is_empty() {
        "-".to_owned()
    } else {
        text
    }
}

impl TextRow for Store {
    const HEADER: &'static [&'static str] =
        &["NAME", "LOCKFILE", "SIZE", "IN_USE", "BUILT", "PATH"];

    fn row(&self) -> Vec<String> {
        vec![
            self.name.clone(),
            self.lockfile_hash.chars().take(OP_WIDTH).collect(),
            size(self.bytes),
            self.in_use_by.to_string(),
            or_dash(self.built_at.as_deref()),
            self.path.clone(),
        ]
    }
}

/// Only the path, so `cd "$(reef ws create -o text)"` works.
impl TextRender for Created {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        writeln!(w, "{}", self.workspace.path)
    }
}

/// The path, which a move keeps, so `cd "$(reef ws move -o text ...)"` works
/// as after `ws create`.
impl TextRender for Moved {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        writeln!(w, "{}", self.workspace.path)
    }
}

/// `ws list`'s DISK cell (#272): what the workspace costs, `~` after it
/// when the walk was incomplete, `-` when unmeasured.
fn disk_cell(disk: Option<&reef_client::json::WorkspaceDisk>) -> String {
    disk.map_or_else(
        || "-".to_owned(),
        |disk| {
            let mut cell = size(disk.cost());
            if disk.incomplete {
                cell.push('~');
            }
            cell
        },
    )
}

/// `ws inspect`'s disk line (#272): `1.2 GiB unshared; tracked 40 KiB,
/// build output 1.2 GiB (target 1.1 GiB, node_modules 80 MiB); 12,034
/// entries; measured 2026-11-13T10:00:00.000Z`.
fn disk_line(disk: &reef_client::json::WorkspaceDisk) -> String {
    let unshared = disk.unshared_bytes.map_or_else(
        || "unshared not known on this filesystem".to_owned(),
        |bytes| format!("{} unshared", size(bytes)),
    );
    let largest = if disk.largest.is_empty() {
        String::new()
    } else {
        format!(
            " ({})",
            disk.largest
                .iter()
                .map(|dir| format!("{} {}", dir.path, size(dir.bytes)))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let mut line = format!(
        "{unshared}; tracked {}, build output {}{largest}; {} entries; measured {}",
        size(disk.tracked_bytes),
        size(disk.build_bytes),
        disk.files,
        or_dash(disk.measured_at.as_deref())
    );
    if disk.incomplete {
        line.push_str("; incomplete (a cap stopped the walk)");
    }
    if !disk.missing_dependencies.is_empty() {
        line.push_str("; dependencies not installed in ");
        line.push_str(&disk.missing_dependencies.join(", "));
    }
    line
}

/// Overlaps a text form lists at most (#263); the rest are counted.
pub(crate) const OVERLAP_LINES: usize = 3;

/// An overlap's change as text shows it: the first 12 characters of its
/// reverse hex, as `here` shows the workspace's own.
pub(crate) fn overlap_change(overlap: &Overlap) -> String {
    overlap.change_id_reverse_hex.chars().take(12).collect()
}

/// Who is on an overlapping change: `workspace <id> (<owner>)`,
/// `released workspace <id> (<owner>)`, or `change <change> by <author>`.
pub(crate) fn overlap_who(overlap: &Overlap) -> String {
    let change = overlap_change(overlap);
    match &overlap.workspace_id {
        Some(id) if overlap.active => format!("workspace {id} ({})", overlap.owner),
        Some(id) => format!("released workspace {id} ({})", overlap.owner),
        None => format!("change {change} by {}", overlap.owner),
    }
}

/// An overlap's line: `Also changing src/lib.rs (+2 more): workspace
/// 1111222233334444 (claude@host); reef diff -r kxyzpqrsxxxx`.
pub(crate) fn overlap_line(overlap: &Overlap) -> String {
    let change = overlap_change(overlap);
    let first = overlap.paths.first().map_or("-", String::as_str);
    let more = (overlap.path_count as usize).saturating_sub(1);
    let more = if more > 0 {
        format!(" (+{more} more)")
    } else {
        String::new()
    };
    format!(
        "Also changing {first}{more}: {}; reef diff -r {change}",
        overlap_who(overlap)
    )
}

/// The overlap lines a text form prints: at most [`OVERLAP_LINES`] of
/// `overlaps`, then `... and N more changing the same paths` from
/// `overlap_count`.
pub(crate) fn overlap_lines(overlaps: &[Overlap], overlap_count: u32) -> Vec<String> {
    let mut lines: Vec<String> = overlaps
        .iter()
        .take(OVERLAP_LINES)
        .map(overlap_line)
        .collect();
    let more = (overlap_count as usize).saturating_sub(lines.len());
    if more > 0 {
        lines.push(format!("... and {more} more changing the same paths"));
    }
    lines
}

/// Who moved a workspace's change (#424): `Workspace <id> (<owner>)`, or a
/// write outside one.
fn mover_text(moved: &BaseMove) -> String {
    let owner = moved.by_owner.as_str();
    match (&moved.by_workspace_id, owner.is_empty()) {
        (Some(id), true) => format!("Workspace {id}"),
        (Some(id), false) => format!("Workspace {id} ({owner})"),
        (None, true) => "A write outside a workspace".to_owned(),
        (None, false) => format!("A write outside a workspace ({owner})"),
    }
}

/// Where a store note's reader removes a symlinked store's link.
#[derive(Clone, Copy)]
pub(crate) enum StoreRemoval {
    /// At the workspace's path: `ws create` and `reef here`, whose
    /// workspace outlives the command.
    AtPath,
    /// Inside the next `ws run`: a plain `ws run` releases its workspace
    /// when the command exits, so a path it printed is gone by then.
    InRun,
}

/// #278: a sentence for each store still mounted in `ws`: read-only, and
/// how to install into the workspace anyway. A symlink the agent removed is
/// no longer the store; a remote daemon's paths cannot be checked here.
pub(crate) fn read_only_stores_text(ws: &Workspace, removal: StoreRemoval) -> Option<String> {
    let sentences: Vec<String> = ws
        .stores
        .iter()
        .filter_map(|store| {
            let path = Path::new(&ws.path).join(&store.mount);
            let installed = if store.verified {
                ", installed from its lockfile"
            } else {
                ""
            };
            let named = format!(
                "{} is the read-only store {}{installed}: an install that empties it, such as `npm ci`,",
                store.mount, store.name
            );
            if store.mode == "bind" {
                return Some(format!(
                    "{named} fails, and a bind mount cannot be removed from inside the workspace."
                ));
            }
            let linked = std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_symlink());
            if !linked && !super::remote_mode() {
                return None;
            }
            let way_out = match removal {
                StoreRemoval::AtPath => {
                    let rm = shell_line(&["rm".to_owned(), path.display().to_string()]);
                    format!("`{rm}` first")
                }
                StoreRemoval::InRun => {
                    let rm = shell_line(&["rm".to_owned(), store.mount.clone()]);
                    let spec = std::fs::read_to_string(Path::new(&ws.path).join("reef.toml"));
                    match spec.ok().and_then(|spec| store_install(&spec, &store.name)) {
                        Some(build) => {
                            let run = shell_line(&[
                                "reef".to_owned(),
                                "ws".to_owned(),
                                "run".to_owned(),
                                "--".to_owned(),
                                "sh".to_owned(),
                                "-c".to_owned(),
                                format!("{rm} && {}", shell_line(&build)),
                            ]);
                            format!("remove the link in the same run, as in `{run}`")
                        }
                        None => format!(
                            "remove the link with `{rm}` and run the store's install in the same `reef ws run`"
                        ),
                    }
                }
            };
            Some(format!(
                "{named} fails with EACCES. To install your own copy, {way_out}."
            ))
        })
        .collect();
    (!sentences.is_empty()).then(|| sentences.join(" "))
}

/// The `build` argv of the `[[store]]` named `name` in the text of a
/// `reef.toml`, when an agent can run it as is from the workspace root,
/// where `ws run` starts and the daemon runs a build. `None` when the store
/// is not there, when its build needs `[store.env]` or `REEF_STORE_*`,
/// which only the daemon sets, or when a word holds a control character
/// that would reach the terminal. `reef` does not link the daemon's spec
/// parser (R2.05), so this reads the two keys it needs.
fn store_install(spec: &str, name: &str) -> Option<Vec<String>> {
    let doc: toml_edit::DocumentMut = spec.parse().ok()?;
    let store = doc
        .get("store")?
        .as_array_of_tables()?
        .iter()
        .find(|store| store.get("name").and_then(toml_edit::Item::as_str) == Some(name))?;
    if store
        .get("env")
        .and_then(toml_edit::Item::as_table_like)
        .is_some_and(|env| !env.is_empty())
    {
        return None;
    }
    let build = store
        .get("build")?
        .as_array()?
        .iter()
        .map(|word| word.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    let runnable = !build.is_empty()
        && build
            .iter()
            .all(|word| !word.contains("REEF_STORE_") && !word.chars().any(char::is_control));
    runnable.then_some(build)
}

/// The notice a moved workspace shows (#424), in one sentence: who moved
/// its change, how often and when last, and the diff that shows what
/// changed under it. `reef here`, `reef status` and `reef ws inspect`
/// print it.
pub(crate) fn base_moved_text(moved: &BaseMove) -> String {
    let times = match moved.moves {
        1 => "once".to_owned(),
        n => format!("{n} times"),
    };
    let since = moved
        .first_at
        .as_deref()
        .and_then(reef_client::json::clock_of)
        .map_or_else(String::new, |at| format!(" since {at} UTC"));
    let last = match moved.kind.as_deref() {
        Some(kind) => format!(
            " (last: {kind} of change {}, op {})",
            short(&moved.below_change_id_reverse_hex),
            short(&moved.operation_id)
        ),
        None => format!(" (last op {})", short(&moved.operation_id)),
    };
    format!(
        "{} moved this change {times}{since}{last}; see what changed under you: reef diff --from {} --summary",
        mover_text(moved),
        short(&moved.from_commit_id)
    )
}

/// What says that who is built on a workspace's change is not known (#738).
const BUILT_ON_UNREAD: &str = "Could not read who is built on this change.";

/// Who is built on a workspace's change (#424), as one sentence: the first
/// listed, and how many more, or that it could not be read (#738). `None`
/// when none is.
pub(crate) fn built_on_text(workspace: &Workspace) -> Option<String> {
    if workspace.workspaces_above_unread {
        return Some(BUILT_ON_UNREAD.to_owned());
    }
    let above = &workspace.workspaces_above;
    let first = above.first()?;
    let total = workspace
        .workspaces_above_count
        .max(u32::try_from(above.len()).unwrap_or(u32::MAX));
    let mut names = format!("{} ({})", first.id, first.owner);
    if total > 1 {
        let _ = write!(names, ", and {} more ({total} in all)", total - 1);
    }
    Some(format!(
        "Built on this change: {names}. Editing or abandoning it moves them."
    ))
}

/// The lines `reef status` and `reef ws inspect` print for the workspaces
/// built on one's change (#424): a `Built on by:` line per `id (owner)`,
/// then a count of the rest, or that they could not be read (#738).
pub(crate) fn built_on_lines(workspace: &Workspace) -> Vec<String> {
    if workspace.workspaces_above_unread {
        return vec![BUILT_ON_UNREAD.to_owned()];
    }
    let mut lines: Vec<String> = workspace
        .workspaces_above
        .iter()
        .map(|above| format!("Built on by: {} ({})", above.id, above.owner))
        .collect();
    let more = usize::try_from(workspace.workspaces_above_count)
        .unwrap_or(usize::MAX)
        .saturating_sub(lines.len());
    if more > 0 {
        lines.push(format!("Built on by: ... and {more} more"));
    }
    lines
}

/// One workspace a write moved (#424): `moved workspace dc59… (bob) from
/// 2ff0… to 22e1…`.
pub(crate) fn moved_line(moved: &MovedWorkspace) -> String {
    let who = if moved.owner.is_empty() {
        short(&moved.id)
    } else {
        format!("{} ({})", short(&moved.id), moved.owner)
    };
    format!(
        "moved workspace {who} from {} to {}",
        short(&moved.from_commit_id),
        short(&moved.to_commit_id)
    )
}

/// The `moved:` lines a write prints, one per workspace it moved (#424).
pub(crate) fn moved_lines(moved: &[MovedWorkspace]) -> Vec<String> {
    moved
        .iter()
        .map(|moved| format!("moved: {}", moved_line(moved)))
        .collect()
}

/// One line for a disk level that is not `ok` (#272), as `ws list` prints
/// it on stderr: `reef: disk low: 18 GiB free (floor 24 GiB); new
/// workspaces are refused; next: reef ws release <id>`.
pub(crate) fn disk_note(disk: &reef_client::json::DiskStatus) -> String {
    let space = disk.tightest().map_or_else(String::new, |volume| {
        format!(
            ": {} free (floor {})",
            size(volume.usable_free_bytes()),
            size(volume.floor_bytes)
        )
    });
    let budget = if disk.reasons.iter().any(|reason| reason == "over_budget") {
        format!(
            "; Reef holds {} (budget {})",
            size(disk.reef_bytes),
            size(disk.budget_bytes)
        )
    } else {
        String::new()
    };
    let refused = if disk.level == "low" {
        "; new workspaces are refused"
    } else {
        ""
    };
    let next = disk.largest_idle.as_ref().map_or_else(String::new, |idle| {
        format!("; next: reef ws release {}", idle.workspace)
    });
    format!("reef: disk {}{space}{budget}{refused}{next}", disk.level)
}

/// `daemon status`'s disk line (#272): `ok, 96 GiB free (141 GiB with
/// purgeable) of 926 GiB, floor 46 GiB; Reef 12 GiB of a 232 GiB budget`.
fn disk_status_line(disk: Option<&reef_client::json::DiskStatus>) -> String {
    let Some(disk) = disk else {
        return "-".to_owned();
    };
    let volumes = disk
        .volumes
        .iter()
        .map(|volume| {
            let purgeable = volume
                .purgeable_free_bytes
                .filter(|bytes| *bytes > volume.free_bytes)
                .map_or_else(String::new, |bytes| {
                    format!(" ({} with purgeable)", size(bytes))
                });
            format!(
                "{} free{purgeable} of {}, floor {} ({})",
                size(volume.free_bytes),
                size(volume.total_bytes),
                size(volume.floor_bytes),
                volume.holds.join(" and ")
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let budget = if disk.budget_bytes == 0 {
        String::new()
    } else {
        format!(" of a {} budget", size(disk.budget_bytes))
    };
    format!(
        "{}, {volumes}; Reef {}{budget}",
        disk.level,
        size(disk.reef_bytes)
    )
}

impl TextRender for Inspected {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let mut pairs = workspace_pairs(&self.workspace);
        if let Some(step) = &self.workspace.step {
            // #262: what the change needs next, as `reef here` names it.
            let files = match self.workspace.changed_file_count.unwrap_or(0) {
                1 => "1 changed file".to_owned(),
                n => format!("{n} changed files"),
            };
            pairs.push(("step", format!("{step} ({files})")));
        }
        pairs.push((
            "disk_usage",
            self.disk_usage.map_or_else(
                || "-".to_owned(),
                |usage| {
                    format!(
                        "{} bytes in {} changed files (estimate)",
                        usage.allocated_bytes, usage.files_changed
                    )
                },
            ),
        ));
        if let Some(disk) = &self.workspace.disk {
            pairs.push(("disk", disk_line(disk)));
        }
        pairs.push((
            "others_on_change",
            if self.other_workspaces_on_change.is_empty() {
                "-".to_owned()
            } else {
                self.other_workspaces_on_change.join(", ")
            },
        ));
        pairs.push((
            "snapshots",
            format!(
                "{} ({} local)",
                self.snapshot_count, self.workspace.local_snapshot_count
            ),
        ));
        block(w, &pairs)?;
        for line in overlap_lines(&self.workspace.overlaps, self.workspace.overlap_count) {
            writeln!(w, "{line}")?;
        }
        // #424: who moved its change, and who is built on it.
        if let Some(moved) = &self.workspace.base_move {
            writeln!(w, "Base moved: {}", base_moved_text(moved))?;
        }
        for line in built_on_lines(&self.workspace) {
            writeln!(w, "{line}")?;
        }
        if !self.recent_snapshots.is_empty() {
            writeln!(w, "recent_snapshots:")?;
            for snapshot in &self.recent_snapshots {
                writeln!(
                    w,
                    "  {}  {:<8}  {}  {}",
                    or_dash(snapshot.taken_at.as_deref()),
                    snapshot.kind,
                    if snapshot.local { "local" } else { "published" },
                    snapshot.op_id.chars().take(OP_WIDTH).collect::<String>(),
                )?;
            }
        }
        Ok(())
    }
}

/// `daemon status`'s web UI line (#346).
fn web_ui_line(web_ui: Option<&reef_client::json::WebUiStatus>) -> String {
    let Some(web_ui) = web_ui else {
        return "unknown (a daemon before #346)".to_owned();
    };
    let site = web_ui.site.as_deref().map_or_else(
        || "at a port of its own".to_owned(),
        |site| format!("under {site}"),
    );
    match web_ui.state.as_str() {
        "bound" => format!(
            "listening at {}",
            web_ui.origin.as_deref().unwrap_or("unknown")
        ),
        "unbound" => format!("not listening until `reef ui`, then {site}"),
        "not_built" => "not built into this daemon".to_owned(),
        "unavailable" => format!(
            "not listening {site}: {}; do not touch a passkey on a page there",
            web_ui.problem.as_deref().unwrap_or("unknown")
        ),
        other => other.to_owned(),
    }
}

/// `daemon status`'s remote listener line (R2.08).
fn remote_line(remote: Option<&reef_client::json::RemoteListener>) -> String {
    let Some(remote) = remote else {
        return "unknown (a daemon before R2.08)".to_owned();
    };
    match remote.state.as_str() {
        "listening" => {
            let cert = remote
                .certificate
                .as_ref()
                .map_or_else(String::new, |cert| {
                    format!(
                        ", {}, {}, expires {}",
                        cert.fingerprint,
                        cert.source,
                        cert.not_after.as_deref().unwrap_or("?")
                    )
                });
            format!("listening on {}{cert}", remote.address)
        }
        "failed" => format!(
            "failed on {}: {}",
            remote.address,
            remote.error.as_deref().unwrap_or("unknown")
        ),
        state => state.to_owned(),
    }
}

impl TextRender for Status {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let backends = self
            .backends
            .iter()
            .map(|probe| match &probe.reason {
                _ if probe.available => format!("{} ({})", probe.kind, probe.filesystem),
                Some(reason) => format!("{} (unavailable: {reason})", probe.kind),
                None => format!("{} (unavailable)", probe.kind),
            })
            .collect::<Vec<_>>()
            .join(", ");
        block(
            w,
            &[
                ("version", self.version.clone()),
                ("pid", self.pid.to_string()),
                (
                    "uptime",
                    humantime::format_duration(Duration::from_secs(self.uptime_ms / 1000))
                        .to_string(),
                ),
                ("socket", self.socket.clone()),
                ("state_dir", self.state_dir.clone()),
                ("schema_version", self.schema_version.to_string()),
                ("repositories", self.repositories.to_string()),
                ("active_workspaces", self.active_workspaces.to_string()),
                ("backends", backends),
                ("remote", remote_line(self.remote.as_ref())),
                ("web_ui", web_ui_line(self.web_ui.as_ref())),
                ("disk", disk_status_line(self.disk.as_ref())),
            ]
            .into_iter()
            .chain(
                self.build
                    .as_ref()
                    .map(|build| ("build", build_line(build))),
            )
            .chain(self.pushes_attention.map(|count| {
                (
                    "pushes",
                    format!("{count} need attention (`reef landing pushes`)"),
                )
            }))
            .chain(
                self.webhooks
                    .iter()
                    .map(|endpoint| ("webhook", webhook_line(endpoint))),
            )
            .collect::<Vec<_>>(),
        )
    }
}

/// `daemon status`'s line for one `[[webhooks]]` entry (R3.46).
fn webhook_line(endpoint: &reef_client::json::WebhookEndpoint) -> String {
    let last = if endpoint.last_status == 0 {
        "none".to_owned()
    } else {
        match endpoint
            .last_attempt_at
            .as_deref()
            .and_then(reef_client::json::clock_seconds_of)
        {
            Some(at) => format!("{} at {at}", endpoint.last_status),
            None => endpoint.last_status.to_string(),
        }
    };
    format!(
        "{} {}: {} waiting, last {last}",
        endpoint.name, endpoint.address, endpoint.waiting
    )
}

/// `daemon status`'s build limit line (#271).
fn build_line(build: &reef_client::json::BuildStatus) -> String {
    if !build.enabled {
        return "off ([build] limit = false)".to_owned();
    }
    let mut line = format!(
        "{} jobs, {} builder{} (share {})",
        build.jobs,
        build.builders,
        if build.builders == 1 { "" } else { "s" },
        build.share
    );
    match &build.jobserver {
        Some(path) => {
            let _ = write!(
                line,
                "; jobserver {path}, {} of {} tokens free",
                build.available, build.tokens
            );
        }
        None => line.push_str("; no jobserver"),
    }
    if let Some(cargo) = &build.cargo_config {
        let _ = write!(line, "; cargo config {cargo}");
    }
    if let Some(note) = &build.note {
        let _ = write!(line, " ({note})");
    }
    line
}

/// A byte count in binary units, as `du -h` would: `0 B`, `512 B`,
/// `1.2 GiB`, `41 MiB` (one decimal below ten).
pub(crate) fn size(bytes: u64) -> String {
    reef_client::json::human_bytes(bytes)
}

/// One `ws gc` line after its label: `jj 120 MiB -> 41 MiB, bases 3
/// removed (1.2 GiB; 110 MiB unshared), workspaces 7 rows (18 MiB), stores
/// 0`, without the unshared figure where it was not measured.
fn gc_line(report: &GcReport) -> String {
    let bases = match report.base_bytes_unshared {
        Some(unshared) => format!(
            "{}; {} unshared",
            size(report.base_bytes_freed),
            size(unshared)
        ),
        None => size(report.base_bytes_freed),
    };
    let stores = if report.stores_removed == 0 {
        "0".to_owned()
    } else {
        format!(
            "{} removed ({})",
            report.stores_removed,
            size(report.store_bytes_freed)
        )
    };
    format!(
        "jj {} -> {}, bases {} removed ({bases}), workspaces {} rows ({}), stores {stores}, evidence {} removed, artifacts {} collected ({}), {} kept, provenance {} compacted, {} removed, jobs {} removed",
        size(report.jj_bytes_before),
        size(report.jj_bytes_after),
        report.base_entries_removed,
        report.workspace_rows_removed,
        size(report.wc_bytes_freed),
        report.evidence_removed,
        report.artifacts_collected,
        size(report.artifact_bytes_freed),
        size(report.artifact_bytes),
        report.provenance_compacted,
        report.provenance_removed,
        report.jobs_removed,
    )
}

/// `ws gc`'s result: the reports, a JSON array; in text, one line per
/// repository, then the total, each saying so in a dry run.
#[derive(Serialize)]
#[serde(transparent)]
pub(crate) struct GcReports {
    pub(crate) reports: Vec<GcReport>,
    #[serde(skip)]
    pub(crate) dry_run: bool,
}

impl TextRender for GcReports {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let dry = if self.dry_run { " (dry run)" } else { "" };
        let mut total = GcReport {
            repo_id: String::new(),
            keep_newer: None,
            jj_bytes_before: 0,
            jj_bytes_after: 0,
            reindex_ms: 0,
            jj_error: None,
            base_entries_removed: 0,
            base_bytes_freed: 0,
            // Only when every report has one.
            base_bytes_unshared: if self.reports.is_empty() {
                None
            } else {
                self.reports
                    .iter()
                    .map(|report| report.base_bytes_unshared)
                    .sum()
            },
            workspace_rows_removed: 0,
            wc_bytes_freed: 0,
            stores_removed: 0,
            store_bytes_freed: 0,
            elapsed_ms: 0,
            dry_run: self.dry_run,
            evidence_removed: 0,
            artifacts_collected: 0,
            artifact_bytes_freed: 0,
            artifact_bytes: 0,
            evidence_error: None,
            provenance_compacted: 0,
            provenance_removed: 0,
            provenance_error: None,
            jobs_removed: 0,
            jobs_error: None,
        };
        for report in &self.reports {
            writeln!(w, "repo {}{dry}: {}", report.repo_id, gc_line(report))?;
            total.jj_bytes_before += report.jj_bytes_before;
            total.jj_bytes_after += report.jj_bytes_after;
            total.base_entries_removed += report.base_entries_removed;
            total.base_bytes_freed += report.base_bytes_freed;
            total.workspace_rows_removed += report.workspace_rows_removed;
            total.wc_bytes_freed += report.wc_bytes_freed;
            total.stores_removed += report.stores_removed;
            total.store_bytes_freed += report.store_bytes_freed;
            total.evidence_removed += report.evidence_removed;
            total.artifacts_collected += report.artifacts_collected;
            total.artifact_bytes_freed += report.artifact_bytes_freed;
            total.artifact_bytes += report.artifact_bytes;
            total.provenance_compacted += report.provenance_compacted;
            total.provenance_removed += report.provenance_removed;
            total.jobs_removed += report.jobs_removed;
        }
        writeln!(w, "total{dry}: {}", gc_line(&total))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_install_is_its_build_when_an_agent_can_run_it() {
        let spec = r#"
[[store]]
name = "web"
lockfile = "web/package-lock.json"
mount = "web/node_modules"
build = ["npm", "ci", "--prefix", "web", "--ignore-scripts"]

[[store]]
name = "env"
lockfile = "a.lock"
mount = "a"
build = ["pnpm", "install"]
[store.env]
CI = "1"

[[store]]
name = "dir"
lockfile = "b.lock"
mount = "b"
build = ["sh", "-c", "cp -R x \"$REEF_STORE_DIR\""]
"#;
        assert_eq!(
            store_install(spec, "web").unwrap(),
            ["npm", "ci", "--prefix", "web", "--ignore-scripts"]
        );
        assert_eq!(store_install(spec, "env"), None);
        assert_eq!(store_install(spec, "dir"), None);
        assert_eq!(store_install(spec, "absent"), None);
        assert_eq!(store_install("not toml [", "web"), None);
    }

    #[test]
    fn who_is_built_on_the_change_unread_is_one_line() {
        let workspace = Workspace::from(&reef_api::v1::Workspace {
            workspaces_above_unread: true,
            ..Default::default()
        });
        let line = "Could not read who is built on this change.";
        assert_eq!(built_on_lines(&workspace), [line]);
        assert_eq!(built_on_text(&workspace).as_deref(), Some(line));
    }

    #[test]
    fn the_web_ui_line_says_whose_the_address_is() {
        let line = |state: &str, origin: Option<&str>, site: Option<&str>| {
            web_ui_line(Some(&reef_client::json::WebUiStatus {
                state: state.to_owned(),
                origin: origin.map(str::to_owned),
                site: site.map(str::to_owned),
                problem: (state == "unavailable").then(|| "another process answers".to_owned()),
            }))
        };
        let site = Some("http://reef.localhost:17333");
        let origin = "http://0123456789abcdef.reef.localhost:17333";
        assert_eq!(
            line("bound", Some(origin), site),
            format!("listening at {origin}")
        );
        assert_eq!(
            line("unbound", None, site),
            "not listening until `reef ui`, then under http://reef.localhost:17333"
        );
        assert_eq!(
            line("unbound", None, None),
            "not listening until `reef ui`, then at a port of its own"
        );
        assert_eq!(
            line("unavailable", None, site),
            "not listening under http://reef.localhost:17333: another process answers; do not touch a passkey on a page there"
        );
        assert_eq!(line("disabled", None, site), "disabled");
        assert!(web_ui_line(None).starts_with("unknown"));
    }

    #[test]
    fn overlaps_print_three_lines_then_a_count() {
        let overlap = |n: u32, workspace: Option<&str>, active: bool| Overlap {
            change_id: String::new(),
            change_id_reverse_hex: format!("{n}zyxwvutsrqponmlk"),
            commit_id: String::new(),
            workspace_id: workspace.map(str::to_owned),
            owner: format!("bot-{n}"),
            active,
            paths: vec!["src/lib.rs".into()],
            path_count: n,
            written_at: None,
        };
        let ws = Workspace {
            overlaps: vec![
                overlap(1, Some("1111222233334444"), true),
                overlap(2, Some("5555666677778888"), false),
                overlap(3, None, false),
                overlap(4, None, false),
            ],
            overlap_count: 5,
            ..Workspace::from(&reef_api::v1::Workspace::default())
        };
        assert_eq!(
            overlap_lines(&ws.overlaps, ws.overlap_count),
            [
                "Also changing src/lib.rs: workspace 1111222233334444 (bot-1); reef diff -r 1zyxwvutsrqp",
                "Also changing src/lib.rs (+1 more): released workspace 5555666677778888 (bot-2); reef diff -r 2zyxwvutsrqp",
                "Also changing src/lib.rs (+2 more): change 3zyxwvutsrqp by bot-3; reef diff -r 3zyxwvutsrqp",
                "... and 2 more changing the same paths",
            ]
        );
        let none = Workspace::from(&reef_api::v1::Workspace::default());
        assert_eq!(
            overlap_lines(&none.overlaps, none.overlap_count),
            Vec::<String>::new()
        );
    }

    #[test]
    fn sizes_use_binary_units() {
        assert_eq!(size(0), "0 B");
        assert_eq!(size(512), "512 B");
        assert_eq!(size(1536), "1.5 KiB");
        assert_eq!(size(41 << 20), "41 MiB");
        assert_eq!(size((12 << 30) / 10), "1.2 GiB");
    }

    #[test]
    fn gc_reports_read_as_one_line_each_and_a_total() {
        let report = |id: &str, before: u64, after: u64, unshared: Option<u64>| GcReport {
            repo_id: id.to_owned(),
            keep_newer: None,
            jj_bytes_before: before,
            jj_bytes_after: after,
            reindex_ms: 5,
            jj_error: None,
            base_entries_removed: 3,
            base_bytes_freed: (12 << 30) / 10,
            base_bytes_unshared: unshared,
            workspace_rows_removed: 7,
            wc_bytes_freed: 18 << 20,
            stores_removed: 0,
            store_bytes_freed: 0,
            elapsed_ms: 9,
            dry_run: false,
            evidence_removed: 2,
            artifacts_collected: 1,
            artifact_bytes_freed: 3 << 20,
            artifact_bytes: 5 << 20,
            evidence_error: None,
            provenance_compacted: 4,
            provenance_removed: 1,
            provenance_error: None,
            jobs_removed: 6,
            jobs_error: None,
        };
        let reports = GcReports {
            reports: vec![
                report("aaaa", 120 << 20, 41 << 20, Some(110 << 20)),
                report("bbbb", 0, 0, None),
            ],
            dry_run: false,
        };
        let mut buffer = Vec::new();
        reports.render(&mut buffer).unwrap();
        assert_eq!(
            String::from_utf8(buffer).unwrap(),
            "repo aaaa: jj 120 MiB -> 41 MiB, bases 3 removed (1.2 GiB; 110 MiB unshared), workspaces 7 rows (18 MiB), stores 0, evidence 2 removed, artifacts 1 collected (3.0 MiB), 5.0 MiB kept, provenance 4 compacted, 1 removed, jobs 6 removed\n\
             repo bbbb: jj 0 B -> 0 B, bases 3 removed (1.2 GiB), workspaces 7 rows (18 MiB), stores 0, evidence 2 removed, artifacts 1 collected (3.0 MiB), 5.0 MiB kept, provenance 4 compacted, 1 removed, jobs 6 removed\n\
             total: jj 120 MiB -> 41 MiB, bases 6 removed (2.4 GiB), workspaces 14 rows (36 MiB), stores 0, evidence 4 removed, artifacts 2 collected (6.0 MiB), 10 MiB kept, provenance 8 compacted, 2 removed, jobs 12 removed\n"
        );
        let json = serde_json::to_value(&reports).unwrap();
        assert!(json.is_array(), "{json}");
        assert_eq!(json[0]["base_bytes_unshared"], 115_343_360);
        assert!(json[1]["base_bytes_unshared"].is_null(), "{json}");

        // With every report measured, the total sums them.
        let reports = GcReports {
            reports: vec![
                report("aaaa", 0, 0, Some(110 << 20)),
                report("bbbb", 0, 0, Some(10 << 20)),
            ],
            dry_run: false,
        };
        let mut buffer = Vec::new();
        reports.render(&mut buffer).unwrap();
        let text = String::from_utf8(buffer).unwrap();
        assert!(
            text.ends_with("total: jj 0 B -> 0 B, bases 6 removed (2.4 GiB; 120 MiB unshared), workspaces 14 rows (36 MiB), stores 0, evidence 4 removed, artifacts 2 collected (6.0 MiB), 10 MiB kept, provenance 8 compacted, 2 removed, jobs 12 removed\n"),
            "{text}"
        );
    }

    #[test]
    fn spans_use_the_largest_unit() {
        assert_eq!(span(45_000), "45s");
        assert_eq!(span(12 * 60_000 + 5), "12m");
        assert_eq!(span(3 * 3_600_000), "3h");
        assert_eq!(span(-2 * 86_400_000), "2d");
    }

    #[test]
    fn leases_read_as_time_left_or_ago() {
        let lease = |expires: i64| Lease {
            id: String::new(),
            owner: String::new(),
            issued_at: None,
            expires_at: None,
            expires_at_ms: Some(expires),
            last_heartbeat_at: None,
            length_ms: 0,
            grace_ms: 0,
            state: "active".to_owned(),
            end_reason: None,
            heartbeat_every_ms: None,
        };
        assert_eq!(lease_text(Some(&lease(1_000 + 720_000)), 1_000), "12m left");
        assert_eq!(lease_text(Some(&lease(1_000)), 181_000), "expired 3m ago");
        assert_eq!(lease_text(None, 0), "-");
        let ended = Lease {
            state: "ended".to_owned(),
            end_reason: Some("expired".to_owned()),
            ..lease(1_000)
        };
        assert_eq!(lease_text(Some(&ended), 181_000), "ended (expired)");
    }

    #[test]
    fn long_names_are_cut() {
        assert_eq!(truncate("short", 40), "short");
        let long = "x".repeat(50);
        assert_eq!(truncate(&long, 40).len(), 40);
        assert!(truncate(&long, 40).ends_with("..."));
    }
}
