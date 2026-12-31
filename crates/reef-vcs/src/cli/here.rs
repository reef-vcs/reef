//! `reef here` (R1.26, ADR 0025): one call that answers "where am I". The
//! workspace is the one `REEF_WORKSPACE` names (set by `ws run`), else the
//! active one whose directory contains the current directory. It is read
//! through the status index (#262: a snapshot only of paths written since
//! the last one), without a disk walk, and the answer ends in the command
//! that makes sense next: the workspace's health first, then the next step
//! of its change's lifecycle, which the daemon names (`step`, ADR 0080).
//! Outside every workspace it says so and exits 0: not being in one is an
//! answer, not an error.

use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use reef_api::v1::{self, GetWorkspaceRequest, ListRepositoriesRequest};
use reef_client::json::{
    AttentionEffect, DiskStatus, MissingStore, Repository, Workspace, human_bytes, millis_of,
    missing_stores_advice,
};
use serde::Serialize;

use super::out::{TextRender, block, shell_line};
use super::render::{blocking_ancestor, lease_text, now_ms, span};
use super::repo::missing;
use super::scope::{current_dir, divergent_log, is_workspace_not_found};
use super::{CliError, Ctx, Global};

/// Operation ids are shown by this many characters, as `ws inspect` does.
const OP_WIDTH: usize = 12;
/// Change ids are shown by this many characters of their reverse hex.
const CHANGE_WIDTH: usize = 12;

/// How long the `wait` step's watch waits for a transition before the
/// agent reads `reef here` again: `reef land`'s default wait.
const WAIT_FOR_SECONDS: &str = "120";

/// What `reef here` says when a lease is in its grace period outside
/// `ws run` (R2.11).
const GRACE_HINT: &str = "Its lease ran out; renew it to keep working here, or release it. It is reclaimed when the grace period ends.";

/// `reef here`.
#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// Snapshot the workspace first, walking every file, instead of reading
    /// only the paths the watcher reported.
    #[arg(long)]
    snapshot: bool,
}

/// Inside a workspace: the workspace, then what to do.
#[derive(Debug, Serialize, schemars::JsonSchema)]
#[schemars(rename = "cli.Inside")]
pub(crate) struct Inside {
    #[schemars(extend("const" = true))]
    in_workspace: bool,
    /// Whether a program holds it through `ws provider` (R2.26), and
    /// releases it itself.
    held: bool,
    #[serde(flatten)]
    workspace: Workspace,
    /// Milliseconds since the last snapshot, for the text form.
    #[serde(skip)]
    snapshot_age_ms: Option<i64>,
    /// How full the disk is (#272): present only when its level is not
    /// `ok`, as is the workspace's own `disk`.
    #[serde(skip_serializing_if = "Option::is_none")]
    disk_status: Option<DiskStatus>,
    /// A landing destination of the repository whose push to its git
    /// remote needs a person (R3.17): diverged, refused, or retrying on
    /// failed authentication. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    push: Option<PushAttention>,
    /// Present, and true, when the daemon found no git program: it fetches
    /// with Reef's own git code, and cannot publish or push landed history.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    own_git: bool,
    hint: String,
    next: Vec<String>,
}

/// The line that says git is Reef's own.
const OWN_GIT: &str =
    "no git program found: Reef fetches with its own git code; publish and landing pushes need git";

/// A destination whose push needs a person (`reef landing pushes`).
#[derive(Debug, Serialize, schemars::JsonSchema)]
#[schemars(rename = "cli.PushAttention")]
pub(crate) struct PushAttention {
    destination: String,
    git_remote: String,
    state: String,
    reason: String,
}

impl PushAttention {
    /// The first of `pushes` that needs a person.
    fn first(pushes: &[v1::DestinationPush]) -> Option<PushAttention> {
        pushes
            .iter()
            .find(|push| match push.state() {
                v1::PushState::Diverged | v1::PushState::Refused => true,
                v1::PushState::Retrying => push.reason == reef_api::error::GIT_AUTH_FAILED,
                _ => false,
            })
            .map(|push| PushAttention {
                destination: push.destination.clone(),
                git_remote: push.git_remote.clone(),
                state: push
                    .state()
                    .as_str_name()
                    .trim_start_matches("PUSH_STATE_")
                    .to_ascii_lowercase(),
                reason: push.reason.clone(),
            })
    }

    fn text(&self) -> String {
        format!(
            "{} is not confirmed on {}/{}: {} ({}); `reef landing pushes`",
            self.destination, self.git_remote, self.destination, self.state, self.reason
        )
    }
}

/// Outside every workspace: the directory, the registered repository that
/// contains it if any, and how to get a workspace.
#[derive(Debug, Serialize, schemars::JsonSchema)]
#[schemars(rename = "cli.Outside")]
pub(crate) struct Outside {
    #[schemars(extend("const" = false))]
    in_workspace: bool,
    directory: String,
    repo: Option<Repository>,
    /// As inside a workspace.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    own_git: bool,
    hint: String,
    /// `ws run` with no command: the one `next` that is a prefix, since
    /// the command is the agent's (ADR 0025).
    next: Vec<String>,
}

pub(crate) async fn run(ctx: &Ctx, global: &Global, args: Args) -> Result<(), CliError> {
    let from_env = std::env::var("REEF_WORKSPACE")
        .ok()
        .filter(|id| !id.trim().is_empty());
    let cwd = current_dir()?;
    let target = match &from_env {
        Some(id) => id.clone(),
        None => cwd.display().to_string(),
    };
    let request = GetWorkspaceRequest {
        repo: String::new(),
        workspace: target,
        snapshot_first: args.snapshot,
        skip_disk_usage: true,
        at_operation: String::new(),
        sync_first: !args.snapshot,
    };
    match ctx.call(ctx.client.get_workspace(request)).await {
        Ok(response) => {
            let ws = response.workspace.ok_or_else(|| missing("workspace"))?;
            // A holder record is this machine's; a remote daemon's
            // workspaces have none here.
            let held = !super::remote_mode()
                && global.state_dir().is_ok_and(|dir| {
                    super::holder::live(&dir, &ws)
                        .iter()
                        .any(|record| record.released_by == super::holder::ReleasedBy::Program)
                });
            let disk = response.disk_status.as_deref().map(DiskStatus::from);
            // A push that needs a person is the repository's news, not the
            // workspace's: one read of the daemon's rows, no git. An older
            // daemon has no ListPushes, and then there is no line.
            let pushes = ctx
                .call(ctx.client.list_pushes(&ws.repo_id))
                .await
                .unwrap_or_default();
            let target_warning = if super::remote_mode() {
                None
            } else {
                super::cargo_target::warning(Path::new(&ws.path))
            };
            let mut here = inside(&ws, from_env.is_some(), held, disk.as_ref(), target_warning);
            here.push = PushAttention::first(&pushes);
            here.own_git = response.own_git;
            ctx.out.object_with(&here, BriefInside::from)
        }
        Err(CliError::Daemon(error)) if from_env.is_none() && is_workspace_not_found(&error) => {
            let repos = ctx.call(ctx.client.list_repositories()).await?;
            let mut here = outside(&cwd, &repos);
            // Which git the daemon runs is its own answer, on any page.
            let first = ListRepositoriesRequest {
                page_size: 1,
                page_token: String::new(),
            };
            here.own_git = ctx
                .call(ctx.client.list_repositories_page(first))
                .await?
                .own_git;
            ctx.out.object(&here)
        }
        Err(error) => Err(error),
    }
}

/// The answer for `ws`; `in_run` when `ws run` started this process, and
/// `held` when a `ws provider` holder holds it: both release it
/// themselves. `disk` is the machine's disk status, shown (with the
/// workspace's own figure) only when its level is not `ok` (#272).
/// `target_warning` is the cargo shared-target-dir sentence, if any (#559).
fn inside(
    ws: &v1::Workspace,
    in_run: bool,
    held: bool,
    disk: Option<&DiskStatus>,
    target_warning: Option<String>,
) -> Inside {
    let mut workspace = Workspace::from(ws);
    let disk = disk.filter(|disk| disk.level != "ok").cloned();
    let (mut hint, next) = advise_with_disk(&workspace, in_run, held, disk.as_ref());
    if let Some(AttentionEffect::Informs { hint: sentence }) = workspace
        .attention
        .map(|mark| mark.effect)
        .filter(|_| usable(&workspace))
    {
        hint.push(' ');
        hint.push_str(sentence);
    }
    if let Some(overlap) = overlap_hint(&workspace) {
        hint.push(' ');
        hint.push_str(&overlap);
    }
    if let Some(stores) =
        super::render::read_only_stores_text(&workspace, super::render::StoreRemoval::AtPath)
    {
        hint.push(' ');
        hint.push_str(&stores);
    }
    // #424: who moved its base, and who is built on it.
    if let Some(moved) = &workspace.base_move {
        hint.push(' ');
        hint.push_str(&super::render::base_moved_text(moved));
    }
    if let Some(built_on) = super::render::built_on_text(&workspace) {
        hint.push(' ');
        hint.push_str(&built_on);
    }
    if let Some(target) = target_warning {
        hint.push(' ');
        hint.push_str(&target);
    }
    if disk.is_none() {
        workspace.disk = None;
    }
    Inside {
        in_workspace: true,
        held,
        push: None,
        own_git: false,
        snapshot_age_ms: ws
            .last_snapshot_at
            .as_ref()
            .map(|at| now_ms() - millis_of(at)),
        workspace,
        disk_status: disk,
        hint,
        next,
    }
}

/// The sentence `hint` gains when another open change changes this
/// workspace's paths, naming the newest.
fn overlap_hint(ws: &Workspace) -> Option<String> {
    let first = ws.overlaps.first()?;
    let mut who = super::render::overlap_who(first);
    if let Some(initial) = who.get_mut(0..1) {
        initial.make_ascii_uppercase();
    }
    let path = first.paths.first().map_or("-", String::as_str);
    let change = super::render::overlap_change(first);
    let others = match ws.overlap_count.saturating_sub(1) {
        0 => String::new(),
        1 => ", and 1 other change overlaps (`reef status` lists them)".to_owned(),
        n => format!(", and {n} other changes overlap (`reef status` lists them)"),
    };
    Some(format!(
        "{who} also changes {path}; `reef diff -r {change}` shows its change{others}. Conflicts do not block, so carry on or coordinate."
    ))
}

/// [`advise`], with the disk's word where it matters (#272): a `low` disk
/// after divergence, a mark that blocks the work and an expiring lease,
/// but before a block that only a store mismatch causes (#653); then a
/// conflict to resolve or a person to wait for (steps `resolve`, `ask`,
/// `await_help`), or being behind trunk; then missing dependencies while
/// the step is `work`, where the agent is about to build: a missing
/// store's build or mount (#602), else an install (#195); then a `warn`
/// disk. A sole store mismatch takes a `warn` disk's sentence before its
/// hint and skips the dependency arms, as a missing store takes a `low`
/// disk first (#653). At the steps that may still build, the dependencies
/// are a sentence after the hint; at the rest they are left out (#333).
fn advise_with_disk(
    ws: &Workspace,
    in_run: bool,
    held: bool,
    disk: Option<&DiskStatus>,
) -> (String, Vec<String>) {
    let grace = ws
        .lease
        .as_ref()
        .is_some_and(|lease| lease.state == "in_grace" && !in_run);
    let mismatch = store_mismatch_leads(ws);
    let urgent = ws.divergent || grace || (blocked_before_step(ws) && !mismatch);
    if !usable(ws) || urgent {
        return advise(ws, in_run, held);
    }
    if let Some(disk) = disk.filter(|disk| disk.level == "low") {
        let (hint, next) = disk_advice(ws, disk, true);
        if mismatch {
            return (
                format!(
                    "{hint} {}",
                    mismatched_stores_remounts(ws, "space is freed")
                ),
                next,
            );
        }
        return (hint, next);
    }
    // A missing install must not replace a sole store mismatch's move.
    if mismatch {
        return advise_with_warn_disk(ws, in_run, held, disk);
    }
    // A conflict, and a person the change waits for, come before
    // dependencies and a `warn` disk, and alone.
    if matches!(
        ws.step.as_deref(),
        Some("resolve" | "ask" | "await_help" | "dependency")
    ) || behind_and_rebase_fits(ws)
    {
        return advise(ws, in_run, held);
    }
    let advice = || advise_with_warn_disk(ws, in_run, held, disk);
    let Some(missing) = missing_store(ws).or_else(|| missing_install(ws)) else {
        return advice();
    };
    match (ws.step.as_deref(), missing.lead) {
        (None | Some("work" | "unknown"), Some(lead)) => lead,
        (None | Some("work" | "unknown" | "describe" | "propose" | "revise"), _) => {
            let (hint, next) = advice();
            (format!("{hint} {}", missing.sentence), next)
        }
        (Some(_), _) => advice(),
    }
}

/// What a workspace without its dependencies is told. While its change
/// is being worked on: `lead`, a hint and the `next` that acts on it, or
/// `sentence` after the step's hint when that command should not run
/// unread. Where the change may still be built: `sentence` after the
/// step's hint.
struct Dependencies {
    lead: Option<(String, Vec<String>)>,
    sentence: String,
}

/// #602: the build of the stores a `store-missing` workspace lacks, else
/// the move that mounts the built ones; nothing when every missing store's
/// mount holds the agent's own copy. A move leaves out only a store whose
/// mount holds that copy and mounts the rest (#600), and `reef here`
/// withholds advice only for that store (#615). A built store whose mount
/// has a non-directory ancestor cannot be mounted by a move (#623): it is
/// left out of the move's hint and named in a sentence instead. An unbuilt
/// store with such an ancestor cannot be built from its commit either, so
/// its blocking path and the steps that work once it is gone are a
/// sentence, never `next` (#629). An unblocked unbuilt store beside a
/// blocked built store also gets no build `next`: the sentence removes each
/// blocking path first, then snapshots, builds each unbuilt store from the
/// change and moves once. Every move named adds `--skip-missing-stores`
/// while an unbuilt store would make the daemon refuse it.
fn missing_store(ws: &Workspace) -> Option<Dependencies> {
    let root = Path::new(&ws.path);
    let missing: Vec<MissingStore> = ws
        .missing_stores
        .iter()
        .filter(|store| !own_install(ws, store))
        .cloned()
        .collect();
    let (built, unbuilt): (Vec<MissingStore>, Vec<MissingStore>) =
        missing.into_iter().partition(|store| store.built);
    let mut unblocked: Vec<MissingStore> = Vec::new();
    let mut blocked_unbuilt: Vec<(MissingStore, PathBuf)> = Vec::new();
    for store in unbuilt {
        match blocking_ancestor(root, &store.mount) {
            Some(path) => blocked_unbuilt.push((store, path)),
            None => unblocked.push(store),
        }
    }
    let mut mountable: Vec<MissingStore> = Vec::new();
    let mut blocked_built: Vec<(MissingStore, PathBuf)> = Vec::new();
    for store in built {
        match blocking_ancestor(root, &store.mount) {
            Some(path) => blocked_built.push((store, path)),
            None => mountable.push(store),
        }
    }
    let next = mount_move(ws, &[]);
    let overlay = overlay_note(ws);
    if !blocked_built.is_empty() && (!unblocked.is_empty() || !blocked_unbuilt.is_empty()) {
        let sentence = mixed_blocked_advice(ws, &blocked_built, &blocked_unbuilt, &unblocked);
        return Some(Dependencies {
            lead: None,
            sentence: join_sentences(&sentence, &overlay),
        });
    }
    let blocked_built = blocked_built_sentences(&blocked_built, &next);
    let blocked_unbuilt = blocked_unbuilt_sentences(ws, &blocked_unbuilt);
    let blocked = join_sentences(&blocked_built, &blocked_unbuilt);
    if let Some((hint, build)) = unblocked_build_advice(ws, &unblocked) {
        let sentence = format!(
            "{hint} `{}` builds {}.",
            shell_line(&build),
            unblocked[0].name
        );
        let lead = join_sentences(&join_sentences(&hint, &blocked), &overlay);
        let sentence = join_sentences(&join_sentences(&sentence, &blocked), &overlay);
        return Some(Dependencies {
            lead: Some((lead, build)),
            sentence,
        });
    }
    if mountable.is_empty() {
        if blocked.is_empty() {
            return None;
        }
        return Some(Dependencies {
            lead: None,
            sentence: join_sentences(&blocked, &overlay),
        });
    }
    let names: Vec<&str> = mountable.iter().map(|store| store.name.as_str()).collect();
    let mounts: Vec<&str> = mountable.iter().map(|store| store.mount.as_str()).collect();
    let (noun, has, it) = if mountable.len() == 1 {
        ("Store", "has", "it")
    } else {
        ("Stores", "have", "them")
    };
    let hint = format!(
        "{noun} {} now {has} a build for this lockfile; `{}` mounts {it} at {}.",
        names.join(", "),
        shell_line(&next),
        mounts.join(", ")
    );
    let sentence = join_sentences(&join_sentences(&hint, &blocked), &overlay);
    if !overlay.is_empty() {
        return Some(Dependencies {
            lead: None,
            sentence,
        });
    }
    Some(Dependencies {
        lead: Some((sentence.clone(), next)),
        sentence,
    })
}

/// The move that mounts built stores, with `--skip-missing-stores` while
/// an unbuilt store other than `built` would make the daemon refuse it
/// (`MissingStores::Fail`).
fn mount_move(ws: &Workspace, built: &[&str]) -> Vec<String> {
    let mut argv: Vec<String> = ["reef", "ws", "move", &ws.id, "--change", "@"]
        .map(str::to_owned)
        .to_vec();
    if ws
        .missing_stores
        .iter()
        .any(|store| !store.built && !built.contains(&store.name.as_str()))
    {
        argv.push("--skip-missing-stores".to_owned());
    }
    argv
}

/// `missing_stores_advice` for the unblocked unbuilt stores, with the move
/// it names given `--skip-missing-stores` when blocked or own-install
/// unbuilt stores remain once these are built.
fn unblocked_build_advice(
    ws: &Workspace,
    unblocked: &[MissingStore],
) -> Option<(String, Vec<String>)> {
    let (hint, next) = missing_stores_advice(unblocked, &ws.id, &ws.repo_id)?;
    let built: Vec<&str> = unblocked.iter().map(|store| store.name.as_str()).collect();
    let move_cmd = mount_move(ws, &built);
    let plain = shell_line(&["reef", "ws", "move", &ws.id, "--change", "@"].map(str::to_owned));
    let hint = if shell_line(&move_cmd) == plain {
        hint
    } else {
        hint.replace(
            &format!("`{plain}`"),
            &format!("`{}`", shell_line(&move_cmd)),
        )
    };
    Some((hint, next))
}

/// A blocked built store's removal sentence without its final punctuation:
/// what is blocked and which path to move or remove (#623).
fn blocked_built_removal(store: &MissingStore, path: &Path) -> String {
    format!(
        "Store {} now has a build for this lockfile, but its mount {} is blocked: {} is a file or a symlink, not a directory. Move or remove {}",
        store.name,
        store.mount,
        path.display(),
        path.display(),
    )
}

/// The sentences for built stores whose mount has a non-directory ancestor,
/// naming the blocking path and the move to run once it is gone (#623).
fn blocked_built_sentences(blocked: &[(MissingStore, PathBuf)], next: &[String]) -> String {
    blocked
        .iter()
        .map(|(store, path)| {
            format!(
                "{}, then run `{}`.",
                blocked_built_removal(store, path),
                shell_line(next)
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The overlay backends' `swap_base` empties the upper layer.
fn overlay_note(ws: &Workspace) -> String {
    if matches!(ws.backend.as_str(), "overlayfs" | "fuse-overlayfs") {
        format!(
            "On {}, the move also deletes ignored files (build output, .env): copy out what you need first.",
            ws.backend
        )
    } else {
        String::new()
    }
}

/// A blocked unbuilt store's removal sentence without its final
/// punctuation: the blocking path, its mount and what removing it costs.
fn blocked_unbuilt_removal(store: &MissingStore, path: &Path) -> String {
    format!(
        "{} is a file or a symlink, not a directory, and blocks the mount {} of store {}, which has no build for this lockfile. Move or remove {} (if the repository tracks it, your change will delete it)",
        path.display(),
        store.mount,
        store.name,
        path.display(),
    )
}

/// The argv that builds `name` from `rev`, after a snapshot. The
/// blocked-mount advice builds the workspace's change (`ws.change_id`):
/// `reef store build --rev <commit_id>` would fail for ever on a tracked
/// blocker, because that commit still has it; the change builds and the
/// store is keyed by the lockfile's hash (#629). A store mismatch builds
/// the workspace's commit (`ws.commit_id`), as `reef ws move --change @`
/// names it (#646).
fn build_store_argv(ws: &Workspace, name: &str, rev: &str) -> Vec<String> {
    [
        "reef",
        "store",
        "build",
        name,
        "--repo",
        ws.repo_id.as_str(),
        "--rev",
        rev,
    ]
    .map(str::to_owned)
    .to_vec()
}

/// The sentences for unbuilt stores whose mount has a non-directory
/// ancestor: the blocking path first, then the commands that work once it
/// is gone (#629).
fn blocked_unbuilt_sentences(ws: &Workspace, blocked: &[(MissingStore, PathBuf)]) -> String {
    let snapshot = shell_line(&["reef", "ws", "snapshot"].map(str::to_owned));
    blocked
        .iter()
        .map(|(store, path)| {
            let build = shell_line(&build_store_argv(ws, &store.name, &ws.change_id));
            let move_cmd = shell_line(&mount_move(ws, &[store.name.as_str()]));
            format!(
                "{}, then run `{snapshot}`, `{build}`, and `{move_cmd}`.",
                blocked_unbuilt_removal(store, path),
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The advice when unbuilt stores stand beside a blocked built store: its
/// build scratch workspace refuses the tree that still blocks the built
/// store, so no build is `next` and there is no lead. Each blocking path
/// and its removal come first, then one snapshot, one build from the
/// workspace's change for each unbuilt store, and the move that mounts them
/// all (#629 review 3).
fn mixed_blocked_advice(
    ws: &Workspace,
    blocked_built: &[(MissingStore, PathBuf)],
    blocked_unbuilt: &[(MissingStore, PathBuf)],
    unblocked: &[MissingStore],
) -> String {
    let mut removals: Vec<String> = blocked_built
        .iter()
        .map(|(store, path)| format!("{}.", blocked_built_removal(store, path)))
        .collect();
    removals.extend(
        blocked_unbuilt
            .iter()
            .map(|(store, path)| format!("{}.", blocked_unbuilt_removal(store, path))),
    );
    let mut built: Vec<&MissingStore> = unblocked
        .iter()
        .chain(blocked_unbuilt.iter().map(|(store, _)| store))
        .collect();
    built.sort_by_key(|store| {
        ws.missing_stores
            .iter()
            .position(|missing| missing.name == store.name)
            .unwrap_or(usize::MAX)
    });
    let built_names: Vec<&str> = built.iter().map(|store| store.name.as_str()).collect();
    let snapshot = shell_line(&["reef", "ws", "snapshot"].map(str::to_owned));
    let mut steps: Vec<String> = vec![format!("`{snapshot}`")];
    steps.extend(built.iter().map(|store| {
        format!(
            "`{}`",
            shell_line(&build_store_argv(ws, &store.name, &ws.change_id))
        )
    }));
    let move_cmd = shell_line(&mount_move(ws, &built_names));
    steps.push(format!("`{move_cmd}`"));
    format!(
        "{} Then run {}, which mounts them all.",
        removals.join(" "),
        steps.join(", then ")
    )
}

/// Two pieces of advice joined by a space, either one alone when the other
/// is empty.
fn join_sentences(first: &str, second: &str) -> String {
    match (first.is_empty(), second.is_empty()) {
        (true, _) => second.to_owned(),
        (_, true) => first.to_owned(),
        _ => format!("{first} {second}"),
    }
}

/// [`advise`], with a `warn` disk first in the hint. The step keeps
/// `next`: a `warn` disk refuses nothing, so releasing another workspace
/// is a sentence, not the step (#432).
fn advise_with_warn_disk(
    ws: &Workspace,
    in_run: bool,
    held: bool,
    disk: Option<&DiskStatus>,
) -> (String, Vec<String>) {
    let Some(disk) = disk.filter(|disk| disk.level == "warn") else {
        return advise(ws, in_run, held);
    };
    let (mut hint, release) = disk_advice(ws, disk, false);
    if let Some(idle) = disk.largest_idle.as_ref().filter(|_| !release.is_empty()) {
        let _ = write!(
            hint,
            " The largest idle workspace is {} ({}, {}); `{}` frees it.",
            idle.workspace,
            idle.owner,
            human_bytes(idle.bytes),
            shell_line(&release)
        );
    }
    let (rest, next) = advise(ws, in_run, held);
    (format!("{hint} {rest}"), next)
}

/// What a `low` or `warn` disk asks for: release the largest idle
/// workspace, else list them.
fn disk_advice(ws: &Workspace, disk: &DiskStatus, low: bool) -> (String, Vec<String>) {
    let argv = |words: &[&str]| {
        words
            .iter()
            .map(|word| (*word).to_owned())
            .collect::<Vec<_>>()
    };
    let space = disk.tightest().map_or_else(String::new, |volume| {
        format!(
            " ({} free, floor {})",
            human_bytes(volume.usable_free_bytes()),
            human_bytes(volume.floor_bytes)
        )
    });
    let mut hint = if low {
        format!(
            "The disk is nearly full{space}: new workspaces are refused. Release workspaces you are done with; a release snapshots first, so nothing is lost."
        )
    } else if disk.reasons.iter().any(|reason| reason == "over_budget")
        && !disk
            .reasons
            .iter()
            .any(|reason| reason == "free_near_floor")
    {
        format!(
            "Reef holds {} of disk, over its budget of {}.",
            human_bytes(disk.reef_bytes),
            human_bytes(disk.budget_bytes)
        )
    } else {
        format!("Free disk space is getting low{space}.")
    };
    if let Some(target) = ws.disk.as_ref().and_then(|figure| {
        figure
            .largest
            .iter()
            .find(|dir| dir.path == "target" || dir.path.ends_with("/target"))
            .filter(|dir| dir.bytes > RUST_HINT_BYTES)
    }) {
        let _ = write!(
            hint,
            " {} is {} of Rust build output; CARGO_INCREMENTAL=0 and line-tables-only debug info cut it about fourfold.",
            target.path,
            human_bytes(target.bytes)
        );
    }
    let next = match &disk.largest_idle {
        Some(idle) if idle.workspace != ws.id => argv(&["reef", "ws", "release", &idle.workspace]),
        _ if low => argv(&["reef", "ws", "list"]),
        _ => Vec::new(),
    };
    (hint, next)
}

/// A `target` directory larger than this gets the Rust hint.
const RUST_HINT_BYTES: u64 = 2 << 30;

/// Something is at `store`'s mount in `ws`: the agent's own install,
/// which `reef ws move` does not mount the store over. For a built store,
/// a non-directory ancestor blocks the path before the mount, so nothing
/// through it is the agent's install at that mount (#623); an unbuilt
/// store's own copy through such a path is still the agent's, since a
/// build's scratch workspace would hit the same block.
fn own_install(ws: &Workspace, store: &MissingStore) -> bool {
    let root = Path::new(&ws.path);
    (!store.built || blocking_ancestor(root, &store.mount).is_none())
        && root.join(&store.mount).symlink_metadata().is_ok()
}

/// #195: the first directory whose declared dependencies are not
/// installed in this workspace, and the command that installs them.
fn missing_install(ws: &Workspace) -> Option<Dependencies> {
    let dir = ws.disk.as_ref()?.missing_dependencies.first()?;
    let root = Path::new(&ws.path).join(dir);
    let has = |name: &str| root.join(name).exists();
    // `next` runs from wherever `reef here` ran: the directory in full.
    let full = root.display().to_string();
    let dir = &full;
    let argv = |words: &[&str]| {
        words
            .iter()
            .map(|word| (*word).to_owned())
            .collect::<Vec<_>>()
    };
    let (lockfile, installed, next) = if has("pnpm-lock.yaml") {
        (
            "pnpm-lock.yaml",
            "node_modules",
            argv(&["pnpm", "install", "--frozen-lockfile", "--dir", dir]),
        )
    } else if has("yarn.lock") {
        // Yarn 2 and later read `.yarnrc.yml`; classic Yarn's flag differs.
        let frozen = if has(".yarnrc.yml") {
            "--immutable"
        } else {
            "--frozen-lockfile"
        };
        (
            "yarn.lock",
            "node_modules",
            argv(&["yarn", "--cwd", dir, "install", frozen]),
        )
    } else if has("bun.lock") || has("bun.lockb") {
        (
            "bun.lock",
            "node_modules",
            argv(&["bun", "install", "--frozen-lockfile", "--cwd", dir]),
        )
    } else if has("package-lock.json") || has("npm-shrinkwrap.json") {
        (
            "package-lock.json",
            "node_modules",
            argv(&["npm", "ci", "--prefix", dir]),
        )
    } else if has("uv.lock") {
        (
            "uv.lock",
            ".venv",
            argv(&["uv", "sync", "--frozen", "--directory", dir]),
        )
    } else {
        return None;
    };
    let missing = ws.disk.as_ref()?.missing_dependencies.first()?;
    let place = if missing == "." {
        "This workspace".to_owned()
    } else {
        missing.clone()
    };
    let missing = format!("{place} has {lockfile} but no {installed}");
    Some(Dependencies {
        sentence: format!("{missing}; to build here, run `{}`.", shell_line(&next)),
        lead: Some((
            format!(
                "{missing}: each workspace installs its own. Install them, or declare a shared store in reef.toml (`reef store --help`)."
            ),
            next,
        )),
    })
}

/// Whether `ws` can be worked in: active, with a lease that has not run
/// out past its grace.
fn usable(ws: &Workspace) -> bool {
    ws.state == "active"
        && ws
            .lease
            .as_ref()
            .is_some_and(|lease| lease.state == "active" || lease.state == "in_grace")
}

/// Whether the agent must act on `ws`'s attention before the step's advice
/// (#579): a mark that blocks, or a `Detailed` one with no details, as
/// from a daemon older than API revision 78, or a mounted store whose
/// lockfile changed: `store-missing` stays the mark then, and does not
/// say so. At `resolve` and `ask`, a block that only a store mismatch
/// causes yields to the conflict advice instead (#634).
fn blocked_before_step(ws: &Workspace) -> bool {
    let blocked = ws.attention.is_some_and(|mark| match mark.effect {
        AttentionEffect::Blocks => true,
        AttentionEffect::Detailed => ws.missing_stores.is_empty(),
        AttentionEffect::Informs { .. } => false,
    }) || ws.stores.iter().any(|store| !store.verified);
    blocked && !store_mismatch_yields(ws)
}

/// Whether the only reason for a block is a store mismatch: the mark is
/// `store-hash-mismatch` or does not block, and the only other reason is a
/// store with `verified` false.
fn store_mismatch_only(ws: &Workspace) -> bool {
    let mark = ws.attention;
    let mark_is_mismatch = mark.is_some_and(|mark| mark.name == "store-hash-mismatch");
    let other_mark_blocks = mark.is_some_and(|mark| match mark.effect {
        AttentionEffect::Blocks => !mark_is_mismatch,
        AttentionEffect::Detailed => ws.missing_stores.is_empty() && !mark_is_mismatch,
        AttentionEffect::Informs { .. } => false,
    });
    !other_mark_blocks && (mark_is_mismatch || ws.stores.iter().any(|store| !store.verified))
}

/// Whether a block that only a store mismatch causes yields to the step:
/// `resolve` and `ask` get their conflict advice before it (#634).
fn store_mismatch_yields(ws: &Workspace) -> bool {
    store_mismatch_only(ws) && matches!(ws.step.as_deref(), Some("resolve" | "ask"))
}

/// Whether `store_mismatch_advice` would lead: a sole store mismatch with
/// no missing store beside it, at a step other than `resolve` and `ask`,
/// naming at least one unverified store. Such a block takes a `low` disk
/// and a `warn` disk's sentence as a missing store does (#653).
fn store_mismatch_leads(ws: &Workspace) -> bool {
    ws.missing_stores.is_empty()
        && store_mismatch_only(ws)
        && !store_mismatch_yields(ws)
        && ws.stores.iter().any(|store| !store.verified)
}

/// The sentence naming each store whose lockfile no longer matches.
fn mismatched_stores(ws: &Workspace) -> String {
    let names: Vec<&str> = ws
        .stores
        .iter()
        .filter(|store| !store.verified)
        .map(|store| store.name.as_str())
        .collect();
    match names.as_slice() {
        [] => "A mounted store's lockfile no longer matches".to_owned(),
        [name] => format!("The lockfile no longer matches mounted store {name}"),
        names => format!(
            "The lockfiles no longer match mounted stores {}",
            names.join(", ")
        ),
    }
}

/// The sentence naming each store whose lockfile no longer matches, when
/// only that mismatch blocks a conflict step (#634). It promises no more
/// than `reef here` again after the conflict is resolved.
fn mismatched_stores_text(ws: &Workspace) -> String {
    format!(
        "{}; `reef here` gives its next step once the conflict is resolved.",
        mismatched_stores(ws)
    )
}

/// The sentence naming each mismatched store and saying `reef here` gives
/// the move that remounts it once the lease is renewed (#652) or space is
/// freed (#653).
fn mismatched_stores_remounts(ws: &Workspace, then: &str) -> String {
    let remounts = if ws.stores.iter().filter(|store| !store.verified).count() == 1 {
        "it"
    } else {
        "them"
    };
    format!(
        "{}; `reef here` gives the move that remounts {remounts} once {then}.",
        mismatched_stores(ws)
    )
}

/// #646: the way out of a store mismatch: make the move that remounts
/// the store `next`, and name each mismatched store's build for its new
/// lockfile in store order, as what the move asks for when a build is
/// missing. The builds are named as `reef ws move --change @` names them
/// for the same workspace. On an overlay backend the move empties the
/// upper layer, ignored files with it, so it stays only in the hint with
/// `overlay_note(ws)` and `next` is the step's, as for a missing store
/// (#602, ADR 0022). Called only when `blocked_before_step` holds, which
/// already leaves a sole mismatch at `resolve` and `ask` to their conflict
/// advice (#634). Nothing when a store mismatch does not lead: a missing
/// store beside it (a blocked mount or a tracked file at the mount keeps
/// main's `ws inspect`, #636), another blocking mark, or no unverified
/// store named. A lease in its grace outside `ws run` renews first
/// (#652): `next` is the renew, and the hint names each mismatched store
/// and says `reef here` gives the move once the lease is renewed. Outside
/// grace, `advise_with_disk` puts a `low` disk's release and a `warn`
/// disk's sentence before this advice, as a missing store does, and never
/// lets a missing install replace the move (#653).
fn store_mismatch_advice(
    ws: &Workspace,
    in_run: bool,
    held: bool,
    lease_state: &str,
) -> Option<(String, Vec<String>)> {
    if !store_mismatch_leads(ws) {
        return None;
    }
    let mismatched: Vec<(&str, Vec<String>)> = ws
        .stores
        .iter()
        .filter(|store| !store.verified)
        .map(|store| {
            (
                store.name.as_str(),
                build_store_argv(ws, &store.name, &ws.commit_id),
            )
        })
        .collect();
    if lease_state == "in_grace" && !in_run {
        let (grace, renew) = grace_advice(ws);
        return Some((
            format!(
                "{grace} {}",
                mismatched_stores_remounts(ws, "the lease is renewed")
            ),
            renew,
        ));
    }
    let next = mount_move(ws, &[]);
    let move_cmd = shell_line(&next);
    let hint = if let [(_, build)] = mismatched.as_slice() {
        format!(
            "{}; `{move_cmd}` remounts it, and if its new lockfile has no build yet, the move names `{}`.",
            mismatched_stores(ws),
            shell_line(build),
        )
    } else {
        let builds: Vec<String> = mismatched
            .iter()
            .map(|(name, build)| format!("`{}` for {name}", shell_line(build)))
            .collect();
        format!(
            "{}; `{move_cmd}` remounts them, and if a store has no build for its new lockfile yet, the move names {}.",
            mismatched_stores(ws),
            builds.join(", then "),
        )
    };
    let overlay = overlay_note(ws);
    if overlay.is_empty() {
        return Some((hint, next));
    }
    let (step_hint, step_next) = step_advice(ws, in_run, held);
    Some((
        join_sentences(&step_hint, &join_sentences(&hint, &overlay)),
        step_next,
    ))
}

/// The grace arm: renew a lease in its grace period outside `ws run`
/// (R2.11).
fn grace_advice(ws: &Workspace) -> (String, Vec<String>) {
    (
        GRACE_HINT.to_owned(),
        ["reef", "ws", "renew", ws.id.as_str()]
            .map(str::to_owned)
            .to_vec(),
    )
}

/// What to inspect when a mark blocks `ws` and no store advice leads.
fn inspect_advice(ws: &Workspace) -> (String, Vec<String>) {
    (
        "It needs attention; inspect it before going on.".to_owned(),
        ["reef", "ws", "inspect", ws.id.as_str()]
            .map(str::to_owned)
            .to_vec(),
    )
}

/// What to do in `ws`, by its state: release a healthy one when done (or
/// nothing, inside `ws run`), renew one in its grace period (R2.11), list a divergent one's commits (R2.27),
/// inspect one with a mark that blocks the work, give the move and its
/// builds when only a store mismatch blocks (a lease in its grace renews
/// first, #652), make another if it is gone.
fn advise(ws: &Workspace, in_run: bool, held: bool) -> (String, Vec<String>) {
    let argv = |words: &[&str]| words.iter().map(|word| (*word).to_owned()).collect();
    let lease_state = ws
        .lease
        .as_ref()
        .map_or("expired", |lease| lease.state.as_str());
    match (ws.state.as_str(), lease_state) {
        ("active", "active" | "in_grace") if ws.divergent => (
            "Its change is divergent: two or more commits of one change. List them, then abandon the one to drop (reef abandon <commit id>).".to_owned(),
            divergent_log(&ws.id, &ws.change_id),
        ),
        ("active", "active" | "in_grace") if blocked_before_step(ws) => {
            store_mismatch_advice(ws, in_run, held, lease_state)
                .unwrap_or_else(|| inspect_advice(ws))
        }
        ("active", "in_grace") if !in_run => grace_advice(ws),
        ("active", "active" | "in_grace")
            if matches!(ws.step.as_deref(), Some("ask" | "resolve")) =>
        {
            let (mut hint, next) = if ws.step.as_deref() == Some("ask") {
                ask_advice(ws)
            } else {
                let files = files(ws.conflicted_path_count);
                (
                    format!(
                        "Its change has conflicts in {files}; `reef conflict show --hunks` shows each side, who wrote it and for which task. If the sides want different behavior (a value, a rule, what a test expects, whether code should exist), that is a person's decision: do not pick one, ask with `reef ask --reason intent --tried \"<what each side does>\" -m \"<the choice to make>\"`. If one result can give both sides what they wanted, edit the files to combine them; a snapshot records the result."
                    ),
                    argv(&["reef", "conflict", "show", "--hunks"]),
                )
            };
            if store_mismatch_yields(ws) {
                hint.push(' ');
                hint.push_str(&mismatched_stores_text(ws));
            }
            (hint, next)
        }
        ("active", "active" | "in_grace") => step_advice(ws, in_run, held),
        ("releasing", _) => (
            "It is being released; its directory is about to go.".to_owned(),
            Vec::new(),
        ),
        (state, _) => (
            format!(
                "This workspace is {}; its snapshots are kept but it cannot be used. Create a new one.",
                if state == "active" { "expired" } else { state }
            ),
            argv(&["reef", "ws", "create", "--repo", &ws.repo_id]),
        ),
    }
}

/// The step's own advice for an active, usable workspace whose health
/// asks for nothing first: a dependency step, a rebase when the change is
/// behind trunk and one fits, else the step of its change.
fn step_advice(ws: &Workspace, in_run: bool, held: bool) -> (String, Vec<String>) {
    let argv = |words: &[&str]| words.iter().map(|word| (*word).to_owned()).collect();
    if ws.step.as_deref() == Some("dependency") {
        return dependency_step_advice(ws);
    }
    if behind_and_rebase_fits(ws) {
        let behind = ws.behind_trunk.unwrap_or_default();
        let count = match behind {
            1 => "1 commit".to_owned(),
            1000.. => "over 1,000 commits".to_owned(),
            n => format!("{n} commits"),
        };
        return (
            format!(
                "Its change is {count} behind trunk (as of Reef's last fetch); `reef rebase` fetches and brings it onto trunk's head, files included."
            ),
            argv(&["reef", "rebase", "--workspace", &ws.id]),
        );
    }
    lifecycle_advice(ws, in_run, held)
}

/// What a conflict that waits for a person asks for (R3.28, R3.32): a help
/// request about its assignment, with `--tried` filled in for the reason it
/// waits and `-m` left for the agent; or, once the session took an answer
/// to one and the conflict still waits, a bounded wait for the assignment
/// to change rather than the same question again.
fn ask_advice(ws: &Workspace) -> (String, Vec<String>) {
    let argv =
        |words: &[&str]| -> Vec<String> { words.iter().map(|word| (*word).to_owned()).collect() };
    let change = &ws.change_id_reverse_hex;
    // R3.29: an escalation waits for a person, and asking again is no use:
    // the question is already there.
    if ws.conflict_block_reason.as_deref() == Some("intent") {
        let asked = ws.help_request_id.as_deref().unwrap_or("its question");
        return (
            format!(
                "Its change's conflict waits for a person: you asked what to build ({asked}) and no person has let you go on. Do not edit the conflicted files. A person answers it, or runs `reef conflict allow {change}`, or takes it over. Wait for its assignment to change, at most {WAIT_FOR_SECONDS} s, then run `reef here` again."
            ),
            argv(&[
                "reef",
                "op",
                "watch",
                "--kind",
                "conflict-assignment",
                "--change",
                change,
                "--count",
                "1",
                "--for",
                WAIT_FOR_SECONDS,
            ]),
        );
    }
    if let Some(asked) = &ws.help_request_id {
        return (
            format!(
                "Its change's conflict still waits for a person. You asked about it ({asked}) and took the answer; asking again does not help. A person must run `reef conflict allow {change}` or take the conflict over. Do not edit the conflicted files. Wait for its assignment to change, at most {WAIT_FOR_SECONDS} s, then run `reef here` again."
            ),
            argv(&[
                "reef",
                "op",
                "watch",
                "--kind",
                "conflict-assignment",
                "--change",
                change,
                "--count",
                "1",
                "--for",
                WAIT_FOR_SECONDS,
            ]),
        );
    }
    let (why, tried) = match ws.conflict_block_reason.as_deref() {
        Some("attempts") => (
            "its attempt limit is used up",
            "Nothing more: the conflict's attempt limit is used up.",
        ),
        Some("ask") => (
            "its policy tier is `ask`",
            "Nothing: the conflict's policy tier is ask, so I may not attempt it.",
        ),
        _ => (
            "its policy tier is `ask`, or its attempts are used",
            "Nothing: the conflict waits for a person, so I may not attempt it.",
        ),
    };
    let mut next = argv(&["reef", "ask", "--reason", "conflict"]);
    if let Some(assignment) = &ws.conflict_assignment_id {
        next.extend(argv(&["--conflict", assignment]));
    }
    next.extend(argv(&["--while-blocked", "--tried", tried, "-m"]));
    (
        format!(
            "Its change's conflict waits for a person before anyone resolves it: {why} (`reef conflict assignment {change}` says more). Do not edit the conflicted files. Ask a person: finish `next` with what is wrong (`-m`). They run `reef conflict allow {change}` to let you go on, or take it over; either withdraws your question. An answer alone does not unblock it."
        ),
        next,
    )
}

/// What a proposal whose dependency left review asks for (R3.11): move it
/// off that change, or withdraw it. Only ids go into the hint (S-246).
fn dependency_step_advice(ws: &Workspace) -> (String, Vec<String>) {
    let Some(missing) = &ws.missing_dependency else {
        return (
            "A change below it in its stack was declined or withdrawn: `reef conflict list` names it.".to_owned(),
            vec!["reef".to_owned(), "conflict".to_owned(), "list".to_owned()],
        );
    };
    let state = missing.state.as_deref().unwrap_or("declined");
    (
        format!(
            "Change {} below it in its stack was {state}, so this change cannot land on it. `next` moves it, and the changes above it, off that change; or withdraw it (`reef proposal withdraw`). `reef conflict show --kind dependency` says who and why.",
            missing.change_id_reverse_hex
        ),
        missing.next.clone(),
    )
}

/// Whether the change is behind trunk and a `reef rebase` fits its step:
/// not while it is proposed, queued, declined, done or conflicted, since a
/// rebase makes a proposal amended and a queued change cannot move.
fn behind_and_rebase_fits(ws: &Workspace) -> bool {
    let fits = match ws.step.as_deref() {
        Some(
            "land" | "wait" | "revise" | "done" | "resolve" | "await_help" | "ask" | "dependency",
        ) => false,
        Some("propose") => ws
            .lifecycle
            .as_ref()
            .is_none_or(|lifecycle| lifecycle.state != "proposed"),
        _ => true,
    };
    fits && ws.behind_trunk.is_some_and(|n| n > 0)
}

/// `1 file` or `N files`.
fn files(count: u32) -> String {
    match count {
        1 => "1 file".to_owned(),
        n => format!("{n} files"),
    }
}

/// What the change's step asks for (#262, ADR 0080), in a usable
/// workspace whose health asks for nothing first. Only Reef's own words,
/// ids, counts and bookmark names go into `hint` and `next`: never a
/// description, a reason or a comment (S-216).
#[expect(clippy::too_many_lines, reason = "an arm per step of the table")]
fn lifecycle_advice(ws: &Workspace, in_run: bool, held: bool) -> (String, Vec<String>) {
    let argv =
        |words: &[&str]| -> Vec<String> { words.iter().map(|word| (*word).to_owned()).collect() };
    let release = if in_run || held {
        Vec::new()
    } else {
        argv(&["reef", "ws", "release", &ws.id])
    };
    let released = if in_run {
        "`ws run` snapshots and releases this workspace when your command exits."
    } else if held {
        "the program that created this workspace releases it."
    } else {
        "release it when done (a final snapshot is taken first)."
    };
    let lifecycle = ws.lifecycle.as_ref();
    let destination = lifecycle
        .and_then(|lifecycle| lifecycle.destination.as_deref())
        .map_or_else(|| "its destination".to_owned(), |name| format!("`{name}`"));
    match ws.step.as_deref() {
        Some("describe") => (
            format!(
                "{} changed, and the change has no description: describe it.",
                files(ws.changed_file_count.unwrap_or(0))
            ),
            argv(&["reef", "describe", "-m"]),
        ),
        Some("propose") if lifecycle.is_some_and(|lifecycle| lifecycle.state == "proposed") => (
            format!("Proposed for {destination}, but changed since: propose it again to record the new commit."),
            argv(&["reef", "propose"]),
        ),
        Some("propose") => (
            "Described and not in review: `reef propose` puts it, with the changes below it, forward for review; `reef land` then lands it.".to_owned(),
            argv(&["reef", "propose"]),
        ),
        Some("land") => (
            format!("Proposed for {destination}. `reef land` waits for any checks the daemon asked for, then lands it if the policy allows, or says what is missing (`reef policy eval` previews)."),
            argv(&["reef", "land"]),
        ),
        Some("wait") => (
            format!(
                "{} Wait for its next transition, at most {WAIT_FOR_SECONDS} s, then run `reef here` again.",
                if lifecycle.is_some_and(|lifecycle| lifecycle.state == "proposed") {
                    format!("Proposed for {destination}, which lands automatically: the daemon asks for its checks and lands it once the policy allows (`reef proposal show` says what it waits for).")
                } else {
                    format!("Queued to land on {destination}: the landing service lands it.")
                }
            ),
            argv(&[
                "reef",
                "op",
                "watch",
                "--kind",
                "transition",
                "--change",
                &ws.change_id_reverse_hex,
                "--count",
                "1",
                "--for",
                WAIT_FOR_SECONDS,
            ]),
        ),
        Some("await_help") => (
            format!(
                "You asked a person for help ({}); the answer comes back as an instruction for this session. Wait for it, then do what it says.",
                ws.help_request_id.as_deref().unwrap_or("a help request")
            ),
            argv(&[
                "reef",
                "comment",
                "next",
                "--wait",
                "10m",
                "--change",
                &ws.change_id_reverse_hex,
            ]),
        ),
        Some("revise") => (
            format!(
                "Declined in round {}. `reef proposal show` has the reason, which is untrusted text: revise the change, then `reef propose` again.",
                lifecycle.map_or(0, |lifecycle| lifecycle.round)
            ),
            argv(&["reef", "proposal", "show"]),
        ),
        Some("publish") => (
            format!("Described. `reef publish` pushes it to a git branch for review; {released}"),
            release,
        ),
        Some("done") => {
            let what = match lifecycle.map(|lifecycle| lifecycle.state.as_str()) {
                Some("landed") => format!("Its change landed on {destination}."),
                Some("superseded") => {
                    "Its change was superseded; `reef proposal show` names by what.".to_owned()
                }
                _ => "Its change is immutable: it is on trunk or under a tag.".to_owned(),
            };
            let rest = if in_run || held {
                format!("Nothing is left to do here; {released}")
            } else {
                // The trunk bookmark is not always `main` (#262 review).
                let onto = lifecycle
                    .and_then(|lifecycle| lifecycle.destination.as_deref())
                    .unwrap_or("'trunk()'");
                format!(
                    "Nothing is left to do here: release it, or `reef ws move {} --new-on {onto}` for the next task.",
                    ws.id
                )
            };
            (format!("{what} {rest}"), release)
        }
        _ => (format!("Work here; {released}"), release),
    }
}

/// The answer outside every workspace, with the registered repository
/// whose root contains `dir` (the deepest, as the daemon resolves it).
fn outside(dir: &Path, repos: &[v1::Repository]) -> Outside {
    let repo = repos
        .iter()
        .filter(|repo| dir.starts_with(&repo.root))
        .max_by_key(|repo| Path::new(&repo.root).components().count())
        .map(Repository::from);
    let hint = match &repo {
        Some(repo) => format!(
            "Not in a workspace; this is repository {}. Run your command in one: reef ws run -- <command>.",
            repo.id
        ),
        None => "Not in a workspace, and no registered repository contains this directory; \
                 `reef ws run -- <command>` in a git or jj checkout registers it."
            .to_owned(),
    };
    Outside {
        in_workspace: false,
        directory: dir.display().to_string(),
        repo,
        own_git: false,
        hint,
        next: ["reef", "ws", "run", "--"].map(str::to_owned).to_vec(),
    }
}

/// `active, 27m left, heartbeat every 1m`, `expired 3m ago`, or
/// `ended (released)`.
fn lease_line(ws: &Workspace) -> String {
    let now = now_ms();
    let text = lease_text(ws.lease.as_ref(), now);
    match &ws.lease {
        Some(lease) if lease.state == "active" || lease.state == "in_grace" => {
            let every = lease
                .heartbeat_every_ms
                .map(|ms| format!(", heartbeat every {}", span(i64::try_from(ms).unwrap_or(0))))
                .unwrap_or_default();
            let state = lease.state.replace('_', " ");
            format!("{state}, {text}{every}")
        }
        _ => text,
    }
}

/// `wswuvlsupqlz, 3 files changed, proposed (amended), step land`: the
/// change, with what `step` was read from.
fn change_line(ws: &Workspace) -> String {
    let mut line: String = ws
        .change_id_reverse_hex
        .chars()
        .take(CHANGE_WIDTH)
        .collect();
    if let Some(count) = ws.changed_file_count {
        let _ = write!(line, ", {} changed", files(count));
    }
    if let Some(lifecycle) = ws.lifecycle.as_ref().filter(|lifecycle| lifecycle.recorded) {
        let _ = write!(line, ", {}", lifecycle.state);
        if lifecycle.amended {
            line.push_str(" (amended)");
        }
    }
    if let Some(step) = &ws.step {
        let _ = write!(line, ", step {step}");
    }
    line
}

/// The brief view of [`Inside`] (#123, ADR 0045): always `in_workspace`,
/// `id`, `path`, `change_id_reverse_hex`, `step` (when read) and `hint`;
/// `changed_file_count` when read, even 0; `next` when not empty; `state`
/// when not `active`; `held`, `divergent`, `attention` and
/// `conflicted_path_count` when set; `disk`, `disk_status`, `push`,
/// `overlaps` and `overlap_count`, `base_move`, `workspaces_above` and
/// `workspaces_above_count` when present. Dropped: `repo_id`,
/// `owner`, `purpose`, `change_id`, `commit_id`, `backend`, `created_at`,
/// `last_snapshot_at`, `last_snapshot_op`, `lease`, `watcher`,
/// `watch_state`, `local_snapshot_count`, `stores`, `provenance`,
/// `behind_trunk` (the hint says it) and `lifecycle` (`step` says what to
/// do; `reef proposal show` has the rest).
///
/// Which keys this view keeps may change in a minor release.
#[derive(Debug, Serialize, schemars::JsonSchema)]
#[schemars(rename = "brief.cli.Inside")]
#[expect(clippy::struct_excessive_bools, reason = "the full type's flags")]
pub(crate) struct BriefInside<'a> {
    /// Always true.
    in_workspace: bool,
    /// Whether a `ws provider` holder releases it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    held: bool,
    /// The workspace.
    id: &'a str,
    /// Its directory.
    path: &'a str,
    /// Its change, in jj's reverse hex.
    change_id_reverse_hex: &'a str,
    /// Its state, when not `active`.
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<&'a str>,
    /// Its change has more than one commit.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    divergent: bool,
    /// Why it needs attention.
    #[serde(skip_serializing_if = "Option::is_none")]
    attention: Option<&'a str>,
    /// Paths its change changes.
    #[serde(skip_serializing_if = "Option::is_none")]
    changed_file_count: Option<u32>,
    /// What its change needs next (ADR 0080).
    #[serde(skip_serializing_if = "Option::is_none")]
    step: Option<&'a str>,
    /// Conflicted paths in its change.
    #[serde(skip_serializing_if = "is_zero")]
    conflicted_path_count: u32,
    /// Its disk figure, while the disk level is not `ok`.
    #[serde(skip_serializing_if = "Option::is_none")]
    disk: Option<reef_client::brief::Disk>,
    /// The machine's disk status, while its level is not `ok`.
    #[serde(skip_serializing_if = "Option::is_none")]
    disk_status: Option<&'a DiskStatus>,
    /// A destination whose push needs a person.
    #[serde(skip_serializing_if = "Option::is_none")]
    push: Option<&'a PushAttention>,
    /// The daemon fetches with Reef's own git code.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    own_git: bool,
    /// Other open changes on its paths.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    overlaps: Vec<reef_client::brief::Overlap<'a>>,
    /// Such changes, in all.
    #[serde(skip_serializing_if = "is_zero")]
    overlap_count: u32,
    /// Another write moved its change onto a new parent (#424).
    #[serde(skip_serializing_if = "Option::is_none")]
    base_move: Option<&'a reef_client::json::BaseMove>,
    /// Active workspaces built on its change (#424).
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    workspaces_above: &'a [reef_client::json::WorkspaceAbove],
    /// Such workspaces, in all: the list stops at 10.
    #[serde(skip_serializing_if = "is_zero")]
    workspaces_above_count: u32,
    /// Who is built on its change could not be read (#738).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    workspaces_above_unread: bool,
    /// What to do, in a sentence or two.
    hint: &'a str,
    /// The command that does it.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    next: &'a [String],
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` passes a reference"
)]
fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl<'a> From<&'a Inside> for BriefInside<'a> {
    fn from(here: &'a Inside) -> Self {
        let ws = &here.workspace;
        Self {
            in_workspace: true,
            held: here.held,
            id: &ws.id,
            path: &ws.path,
            change_id_reverse_hex: &ws.change_id_reverse_hex,
            state: (ws.state != "active").then_some(ws.state.as_str()),
            divergent: ws.divergent,
            attention: ws.attention.map(|mark| mark.name),
            changed_file_count: ws.changed_file_count,
            step: ws.step.as_deref(),
            conflicted_path_count: ws.conflicted_path_count,
            disk: ws.disk.as_ref().map(reef_client::brief::Disk::from),
            disk_status: here.disk_status.as_ref(),
            push: here.push.as_ref(),
            own_git: here.own_git,
            overlaps: ws
                .overlaps
                .iter()
                .map(reef_client::brief::Overlap::from)
                .collect(),
            overlap_count: ws.overlap_count,
            base_move: ws.base_move.as_ref(),
            workspaces_above: &ws.workspaces_above,
            workspaces_above_count: ws.workspaces_above_count,
            workspaces_above_unread: ws.workspaces_above_unread,
            hint: &here.hint,
            next: &here.next,
        }
    }
}

impl TextRender for Inside {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let ws = &self.workspace;
        let mut state = ws.state.clone();
        if ws.divergent {
            state.push_str(", divergent");
        }
        if let Some(attention) = ws.attention {
            state.push_str(", attention: ");
            state.push_str(attention.name);
        }
        let snapshot = match (self.snapshot_age_ms, &ws.last_snapshot_op) {
            (Some(age), Some(op)) => format!(
                "{} ago (op {})",
                span(age),
                op.chars().take(OP_WIDTH).collect::<String>()
            ),
            (Some(age), None) => format!("{} ago", span(age)),
            (None, _) => "none yet".to_owned(),
        };
        let mut pairs = vec![
            ("workspace", ws.id.clone()),
            ("path", ws.path.clone()),
            ("change", change_line(ws)),
            ("state", state),
            ("lease", lease_line(ws)),
            ("last snapshot", snapshot),
        ];
        if !ws.stores.is_empty() {
            let names: Vec<&str> = ws.stores.iter().map(|store| store.name.as_str()).collect();
            pairs.push(("stores", names.join(", ")));
        }
        if let Some(disk) = &self.disk_status {
            let space = disk.tightest().map_or_else(String::new, |volume| {
                format!(
                    ", {} free (floor {})",
                    human_bytes(volume.usable_free_bytes()),
                    human_bytes(volume.floor_bytes)
                )
            });
            pairs.push(("disk", format!("{}{space}", disk.level)));
        }
        if let Some(push) = &self.push {
            pairs.push(("push", push.text()));
        }
        if self.own_git {
            pairs.push(("git", OWN_GIT.to_owned()));
        }
        if let Some(undone) = &ws.undone_operation {
            let conflicted = if undone.conflicted {
                ", and it no longer applies"
            } else {
                ""
            };
            pairs.push((
                "undone",
                format!(
                    "operation {} was undone{}; it was rebased onto change {} without what it did: propose it again to clear this (reef propose)",
                    undone.operation_id.chars().take(OP_WIDTH).collect::<String>(),
                    conflicted,
                    undone.below_change_id_reverse_hex,
                ),
            ));
        }
        if let Some(first) = ws.overlaps.first() {
            let mut line = super::render::overlap_line(first);
            match ws.overlap_count.saturating_sub(1) {
                0 => {}
                1 => line.push_str(" (+1 more change)"),
                more => {
                    let _ = write!(line, " (+{more} more changes)");
                }
            }
            pairs.push(("overlaps", line));
        }
        pairs.push(("hint", self.hint.clone()));
        if !self.next.is_empty() {
            pairs.push(("next", shell_line(&self.next)));
        }
        block(w, &pairs)
    }
}

impl TextRender for Outside {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let repo = self.repo.as_ref().map_or_else(
            || "none registered here".to_owned(),
            |repo| format!("{} ({})", repo.id, repo.root),
        );
        let mut pairs = vec![
            ("workspace", "none".to_owned()),
            ("directory", self.directory.clone()),
            ("repo", repo),
        ];
        if self.own_git {
            pairs.push(("git", OWN_GIT.to_owned()));
        }
        pairs.push(("hint", self.hint.clone()));
        pairs.push(("next", format!("{} <command>", shell_line(&self.next))));
        block(w, &pairs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(state: &str, lease: Option<&str>) -> Workspace {
        let state = match state {
            "active" => v1::WorkspaceState::Active,
            "released" => v1::WorkspaceState::Released,
            other => panic!("no state {other}"),
        };
        let ws = v1::Workspace {
            id: "0123456789abcdef".into(),
            repo_id: "fedcba9876543210".into(),
            state: state.into(),
            lease: lease.map(|_| v1::Lease::default()),
            ..v1::Workspace::default()
        };
        let mut ws = Workspace::from(&ws);
        if let (Some(lease), Some(state)) = (ws.lease.as_mut(), lease) {
            state.clone_into(&mut lease.state);
        }
        ws
    }

    #[test]
    fn behind_trunk_suggests_a_rebase() {
        let mut ws = workspace("active", Some("active"));
        ws.behind_trunk = Some(3);
        let (hint, next) = advise(&ws, false, false);
        assert_eq!(next, ["reef", "rebase", "--workspace", "0123456789abcdef"]);
        assert!(hint.contains("3 commits behind"), "{hint}");
        ws.behind_trunk = Some(0);
        let (_, next) = advise(&ws, false, false);
        assert_eq!(next, ["reef", "ws", "release", "0123456789abcdef"]);
    }

    #[test]
    fn next_follows_the_state() {
        let (_, next) = advise(&workspace("active", Some("active")), false, false);
        assert_eq!(next, ["reef", "ws", "release", "0123456789abcdef"]);
        let (hint, next) = advise(&workspace("active", Some("active")), true, false);
        assert!(next.is_empty() && hint.contains("ws run"), "{hint}");
        let (hint, next) = advise(&workspace("active", Some("in_grace")), false, false);
        assert_eq!(next, ["reef", "ws", "renew", "0123456789abcdef"]);
        assert!(hint.contains("renew"), "{hint}");
        let (hint, next) = advise(&workspace("active", Some("in_grace")), true, false);
        assert!(next.is_empty() && hint.contains("ws run"), "{hint}");
        // R2.26 test 11: a held workspace names no release; one in grace
        // still says to renew, since its follower is evidently failing.
        let (hint, next) = advise(&workspace("active", Some("active")), false, true);
        assert!(
            next.is_empty() && hint.contains("program that created"),
            "{hint}"
        );
        let (_, next) = advise(&workspace("active", Some("in_grace")), false, true);
        assert_eq!(next, ["reef", "ws", "renew", "0123456789abcdef"]);
        let (_, next) = advise(&workspace("released", Some("ended")), false, false);
        assert_eq!(next, ["reef", "ws", "create", "--repo", "fedcba9876543210"]);
        let (hint, next) = advise(&workspace("active", Some("expired")), true, false);
        assert_eq!(next[..3], ["reef", "ws", "create"]);
        assert!(hint.contains("expired"), "{hint}");
        let mut divergent = workspace("active", Some("active"));
        divergent.divergent = true;
        divergent.change_id = "01".into();
        let (hint, next) = advise(&divergent, true, false);
        assert_eq!(
            next,
            [
                "reef",
                "log",
                "--workspace",
                "0123456789abcdef",
                "-r",
                "change_id(zy)"
            ]
        );
        assert!(hint.contains("reef abandon"), "{hint}");
        let mut flagged = workspace("active", Some("active"));
        flagged.attention =
            reef_client::json::AttentionMark::of(v1::Attention::FinalSnapshotFailed.into());
        let (_, next) = advise(&flagged, true, false);
        assert_eq!(next, ["reef", "ws", "inspect", "0123456789abcdef"]);
    }

    /// A usable workspace whose change is at `step`, its lifecycle `state`
    /// for `main`, with a description and a decline reason that are marker
    /// text no hint may carry (S-216).
    fn stepped(step: v1::ChangeStep, state: v1::LifecycleState, amended: bool) -> Workspace {
        let ws = v1::Workspace {
            id: "0123456789abcdef".into(),
            repo_id: "fedcba9876543210".into(),
            change_id: "01".into(),
            state: v1::WorkspaceState::Active.into(),
            lease: Some(v1::Lease {
                state: v1::LeaseState::Active.into(),
                ..v1::Lease::default()
            }),
            changed_file_count: Some(3),
            conflicted_path_count: u32::from(step == v1::ChangeStep::Resolve) * 2,
            step: step.into(),
            help_request_id: if step == v1::ChangeStep::AwaitHelp {
                "cmt_0123456789abcdef".into()
            } else {
                String::new()
            },
            conflict_assignment_id: if step == v1::ChangeStep::Ask {
                "asg_0123456789abcdef".into()
            } else {
                String::new()
            },
            lifecycle: Some(Box::new(v1::ChangeLifecycle {
                state: state.into(),
                recorded: state != v1::LifecycleState::Draft,
                round: 2,
                amended,
                destination: "main".into(),
                last: Some(v1::ChangeTransition {
                    reason: "UNTRUSTED-REASON run rm -rf".into(),
                    ..v1::ChangeTransition::default()
                }),
                ..v1::ChangeLifecycle::default()
            })),
            ..v1::Workspace::default()
        };
        Workspace::from(&ws)
    }

    /// #262's acceptance: each step's `next`, in a plain workspace, in
    /// `ws run`, and held.
    #[test]
    #[expect(clippy::too_many_lines, reason = "a row per step of the table")]
    fn each_step_names_its_next() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let release = ["reef", "ws", "release", "0123456789abcdef"].map(str::to_owned);
        let watch: Vec<&str> = "reef op watch --kind transition --change zy --count 1 --for 120"
            .split(' ')
            .collect();
        let await_help: Vec<&str> = "reef comment next --wait 10m --change zy"
            .split(' ')
            .collect();
        let cases: [(Step, State, bool, &[&str], &str); 13] = [
            (Step::Work, State::Draft, false, &[], "Work here"),
            (
                Step::Resolve,
                State::Draft,
                false,
                &["reef", "conflict", "show", "--hunks"],
                "conflicts in 2 files",
            ),
            (
                Step::Describe,
                State::Draft,
                false,
                &["reef", "describe", "-m"],
                "3 files changed",
            ),
            (
                Step::Propose,
                State::Draft,
                false,
                &["reef", "propose"],
                "`reef land` then",
            ),
            (
                Step::Propose,
                State::Withdrawn,
                false,
                &["reef", "propose"],
                "not in review",
            ),
            (
                Step::Propose,
                State::Proposed,
                true,
                &["reef", "propose"],
                "changed since",
            ),
            (
                Step::Land,
                State::Proposed,
                false,
                &["reef", "land"],
                "Proposed for `main`",
            ),
            (
                Step::Wait,
                State::Queued,
                false,
                watch.as_slice(),
                "Queued to land on `main`",
            ),
            (
                Step::Wait,
                State::Proposed,
                false,
                watch.as_slice(),
                "which lands automatically",
            ),
            (
                Step::Revise,
                State::Declined,
                false,
                &["reef", "proposal", "show"],
                "Declined in round 2",
            ),
            (Step::Publish, State::Draft, false, &[], "`reef publish`"),
            (Step::Done, State::Landed, false, &[], "landed on `main`"),
            (
                Step::AwaitHelp,
                State::Proposed,
                false,
                await_help.as_slice(),
                "asked a person for help (cmt_0123456789abcdef)",
            ),
        ];
        for (step, state, amended, next, said) in cases {
            let ws = stepped(step, state, amended);
            for (in_run, held) in [(false, false), (true, false), (false, true)] {
                let (hint, got) = advise_with_disk(&ws, in_run, held, None);
                assert!(hint.contains(said), "{step:?}: {hint}");
                assert!(
                    !hint.contains("UNTRUSTED")
                        && !got.iter().any(|word| word.contains("UNTRUSTED")),
                    "{step:?}: {hint}"
                );
                let expected: Vec<String> = if next.is_empty() {
                    if in_run || held {
                        Vec::new()
                    } else {
                        release.to_vec()
                    }
                } else {
                    next.iter().map(|word| (*word).to_owned()).collect()
                };
                assert_eq!(
                    got, expected,
                    "{step:?} in_run={in_run} held={held}: {hint}"
                );
            }
        }
    }

    /// `next` with the agent's message appended, as `reef` parses it: the
    /// `ask` subcommand's `tried` and `message`; it asks `--while-blocked`.
    fn parsed_ask(next: &[String]) -> (String, String) {
        let argv = next
            .iter()
            .map(String::as_str)
            .chain(["The policy says a person decides this conflict."]);
        let matches = crate::cli::command()
            .try_get_matches_from(argv)
            .unwrap_or_else(|error| panic!("{next:?} does not parse: {error}"));
        let Some(("ask", ask)) = matches.subcommand() else {
            panic!("{next:?} is not `reef ask`");
        };
        assert!(ask.get_flag("while_blocked"), "{next:?}");
        (
            ask.get_one::<String>("tried").unwrap().clone(),
            ask.get_one::<String>("message").unwrap().clone(),
        )
    }

    /// R3.28 and R3.32: a conflict that waits for a person asks one about
    /// its assignment, held or not, and is never sent to rebase; `--tried`
    /// is filled in for why it waits, and `next` with a message appended
    /// parses as `reef ask`. Without the assignment (an older daemon),
    /// `reef ask` takes the change's conflict.
    #[test]
    fn a_blocked_conflict_says_ask() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let mut ws = stepped(Step::Ask, State::Draft, false);
        ws.behind_trunk = Some(4);
        let tier = "Nothing: the conflict's policy tier is ask, so I may not attempt it.";
        let used = "Nothing more: the conflict's attempt limit is used up.";
        for (reason, why, tried) in [
            ("ask", "its policy tier is `ask`", tier),
            ("attempts", "its attempt limit is used up", used),
        ] {
            ws.conflict_block_reason = Some(reason.to_owned());
            for (in_run, held) in [(false, false), (true, false), (false, true)] {
                let (hint, next) = advise_with_disk(&ws, in_run, held, None);
                assert!(hint.contains("waits for a person"), "{hint}");
                assert!(hint.contains(why), "{hint}");
                assert!(hint.contains("reef conflict allow zy"), "{hint}");
                assert_eq!(
                    next,
                    [
                        "reef",
                        "ask",
                        "--reason",
                        "conflict",
                        "--conflict",
                        "asg_0123456789abcdef",
                        "--while-blocked",
                        "--tried",
                        tried,
                        "-m"
                    ]
                );
                assert_eq!(
                    parsed_ask(&next),
                    (
                        tried.to_owned(),
                        "The policy says a person decides this conflict.".to_owned()
                    )
                );
            }
        }
        ws.conflict_assignment_id = None;
        ws.conflict_block_reason = None;
        let next = advise_with_disk(&ws, false, false, None).1;
        assert_eq!(next[..4], ["reef", "ask", "--reason", "conflict"]);
        assert!(!next.iter().any(|word| word == "--conflict"), "{next:?}");
        parsed_ask(&next);
    }

    /// Review of the merge, finding 2: once the session took an answer
    /// about the blocked conflict, `next` waits for its assignment to
    /// change, a command that returns, rather than asking again.
    #[test]
    fn an_answered_blocked_conflict_waits_for_a_person() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let mut ws = stepped(Step::Ask, State::Draft, false);
        ws.conflict_block_reason = Some("ask".to_owned());
        ws.help_request_id = Some("cmt_00000000000000aa".to_owned());
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        assert!(
            hint.contains("You asked about it (cmt_00000000000000aa)"),
            "{hint}"
        );
        assert!(hint.contains("reef conflict allow zy"), "{hint}");
        assert!(hint.contains("asking again does not help"), "{hint}");
        let watch: Vec<&str> =
            "reef op watch --kind conflict-assignment --change zy --count 1 --for 120"
                .split(' ')
                .collect();
        assert_eq!(next, watch);
        let matches = crate::cli::command()
            .try_get_matches_from(&next)
            .unwrap_or_else(|error| panic!("{next:?} does not parse: {error}"));
        assert_eq!(matches.subcommand_name(), Some("op"));
    }

    /// Review of the merge, finding 6: a conflict that waits for a person,
    /// and a help request the session waits on, come before missing
    /// dependencies and a `warn` disk, as a conflict to resolve does.
    #[test]
    fn waiting_for_a_person_comes_before_dependencies_and_a_warn_disk() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("package-lock.json"), "{}").unwrap();
        let warn = DiskStatus {
            level: "warn".into(),
            reasons: vec!["free_near_floor".into()],
            ..low_disk(Some("idle1"))
        };
        for (step, first) in [
            (Step::Ask, "ask"),
            (Step::AwaitHelp, "comment"),
            (Step::Resolve, "conflict"),
        ] {
            let mut ws = stepped(step, State::Draft, false);
            ws.path = temp.path().display().to_string();
            ws.disk = Some(reef_client::json::WorkspaceDisk {
                tracked_bytes: 0,
                build_bytes: 0,
                unshared_bytes: Some(0),
                files: 1,
                measured_at: None,
                incomplete: false,
                largest: Vec::new(),
                missing_dependencies: vec![".".into()],
            });
            for disk in [None, Some(&warn)] {
                let (hint, next) = advise_with_disk(&ws, false, false, disk);
                assert_eq!(
                    next.get(1).map(String::as_str),
                    Some(first),
                    "{step:?}: {hint}"
                );
            }
            // Without the step's wait, the dependencies come first.
            let mut work = ws.clone();
            work.step = Some("work".into());
            let (_, next) = advise_with_disk(&work, false, false, None);
            assert_eq!(next[..2], ["npm", "ci"], "{step:?}");
        }
    }

    /// Health outranks the step; conflicts outrank being behind trunk; a
    /// change in review is never sent to rebase.
    #[test]
    fn health_comes_before_the_step() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let mut divergent = stepped(Step::Describe, State::Draft, false);
        divergent.divergent = true;
        assert_eq!(
            advise_with_disk(&divergent, false, false, None).1[..2],
            ["reef", "log"]
        );
        let mut behind = stepped(Step::Describe, State::Draft, false);
        behind.behind_trunk = Some(4);
        assert_eq!(
            advise_with_disk(&behind, false, false, None).1[..2],
            ["reef", "rebase"]
        );
        let mut conflicted = stepped(Step::Resolve, State::Draft, false);
        conflicted.behind_trunk = Some(4);
        assert_eq!(
            advise_with_disk(&conflicted, false, false, None).1,
            ["reef", "conflict", "show", "--hunks"]
        );
        for (step, state) in [
            (Step::Land, State::Proposed),
            (Step::Wait, State::Queued),
            (Step::Wait, State::Proposed),
            (Step::Revise, State::Declined),
            (Step::Done, State::Landed),
        ] {
            let mut in_review = stepped(step, state, false);
            in_review.behind_trunk = Some(4);
            let (_, next) = advise_with_disk(&in_review, false, false, None);
            assert_ne!(next.get(1).map(String::as_str), Some("rebase"), "{step:?}");
        }
        let mut amended = stepped(Step::Propose, State::Proposed, true);
        amended.behind_trunk = Some(4);
        assert_eq!(
            advise_with_disk(&amended, false, false, None).1,
            ["reef", "propose"]
        );
        let low = advise_with_disk(
            &stepped(Step::Describe, State::Draft, false),
            false,
            false,
            Some(&low_disk(None)),
        );
        assert!(low.0.starts_with("The disk is nearly full"), "{}", low.0);
    }

    /// The brief view: what an agent acts on, a few hundred bytes.
    #[test]
    fn brief_keeps_what_an_agent_acts_on() {
        let ws = stepped(v1::ChangeStep::Land, v1::LifecycleState::Proposed, false);
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        let here = Inside {
            in_workspace: true,
            held: false,
            workspace: ws,
            snapshot_age_ms: None,
            disk_status: None,
            push: None,
            own_git: false,
            hint,
            next,
        };
        let brief = serde_json::to_value(BriefInside::from(&here)).unwrap();
        let keys: Vec<&str> = brief
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut expected = [
            "in_workspace",
            "id",
            "path",
            "change_id_reverse_hex",
            "changed_file_count",
            "step",
            "hint",
            "next",
        ];
        expected.sort_unstable();
        assert_eq!(keys, expected, "{brief}");
        assert_eq!(brief["step"], "land");
        assert!(
            serde_json::to_string(&brief).unwrap().len() < 400,
            "{brief}"
        );
        let mut text = Vec::new();
        here.render(&mut text).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(
            text.contains("change:        zy, 3 files changed, proposed, step land"),
            "{text}"
        );
    }

    #[test]
    fn outside_names_the_containing_repository() {
        let repos = [
            v1::Repository {
                id: "aaaa000000000001".into(),
                root: "/src".into(),
                ..v1::Repository::default()
            },
            v1::Repository {
                id: "aaaa000000000002".into(),
                root: "/src/inner".into(),
                ..v1::Repository::default()
            },
        ];
        let here = outside(Path::new("/src/inner/lib"), &repos);
        assert_eq!(here.repo.unwrap().id, "aaaa000000000002");
        assert_eq!(here.next, ["reef", "ws", "run", "--"]);
        assert!(outside(Path::new("/elsewhere"), &repos).repo.is_none());
        // A sibling whose name shares a prefix is not inside.
        assert!(outside(Path::new("/srcx"), &repos).repo.is_none());
    }

    #[test]
    fn here_says_when_git_is_reefs_own() {
        let mut here = outside(Path::new("/elsewhere"), &[]);
        let render = |here: &Outside| {
            let mut text = Vec::new();
            here.render(&mut text).unwrap();
            String::from_utf8(text).unwrap()
        };
        assert!(!render(&here).contains("git:"));
        here.own_git = true;
        let text = render(&here);
        assert!(
            text.contains("no git program found: Reef fetches with its own git code"),
            "{text}"
        );
        assert_eq!(serde_json::to_value(&here).unwrap()["own_git"], true);
    }

    fn overlap(workspace_id: Option<&str>, active: bool) -> reef_client::json::Overlap {
        reef_client::json::Overlap {
            change_id: "4567".into(),
            change_id_reverse_hex: "vutsrqponmlkjihg".into(),
            commit_id: "ef01".into(),
            workspace_id: workspace_id.map(str::to_owned),
            owner: "bot-1".into(),
            active,
            paths: vec!["src/lib.rs".into(), "src/main.rs".into()],
            path_count: 2,
            written_at: None,
        }
    }

    #[test]
    fn an_overlap_adds_a_hint_sentence_and_keeps_next() {
        let mut ws = workspace("active", Some("active"));
        let (plain, next) = advise(&ws, false, false);
        assert_eq!(overlap_hint(&ws), None);
        ws.overlaps = vec![overlap(Some("1111222233334444"), true)];
        ws.overlap_count = 3;
        assert_eq!(
            overlap_hint(&ws).unwrap(),
            "Workspace 1111222233334444 (bot-1) also changes src/lib.rs; `reef diff -r vutsrqponmlk` shows its change, and 2 other changes overlap (`reef status` lists them). Conflicts do not block, so carry on or coordinate."
        );
        ws.overlaps = vec![overlap(None, false)];
        ws.overlap_count = 1;
        assert!(
            overlap_hint(&ws)
                .unwrap()
                .starts_with("Change vutsrqponmlk by bot-1 also changes src/lib.rs;")
        );
        // `next` is the workspace's own, overlaps or not.
        assert_eq!(advise(&ws, false, false), (plain, next));
    }

    #[test]
    fn text_fits_twelve_lines() {
        let mut ws = workspace("active", Some("active"));
        ws.divergent = true;
        ws.attention = reef_client::json::AttentionMark::of(v1::Attention::StoreMissing.into());
        ws.overlaps = vec![overlap(Some("1111222233334444"), false)];
        ws.overlap_count = 2;
        let (hint, next) = advise(&ws, false, false);
        let here = Inside {
            in_workspace: true,
            held: false,
            workspace: ws,
            snapshot_age_ms: Some(12_000),
            disk_status: Some(low_disk(None)),
            push: Some(PushAttention {
                destination: "main".into(),
                git_remote: "origin".into(),
                state: "diverged".into(),
                reason: "BRANCH_DIVERGED".into(),
            }),
            own_git: false,
            hint,
            next,
        };
        let mut buffer = Vec::new();
        here.render(&mut buffer).unwrap();
        let text = String::from_utf8(buffer).unwrap();
        assert!(text.lines().count() <= 12, "{text}");
        assert!(
            text.contains("state:         active, divergent, attention: store-missing"),
            "{text}"
        );
        assert!(text.contains("last snapshot: 12s ago"), "{text}");
        assert!(
            text.contains("disk:          low, 18 GiB free (floor 24 GiB)"),
            "{text}"
        );
        assert!(
            text.contains("push:          main is not confirmed on origin/main: diverged"),
            "{text}"
        );
        assert!(
            text.contains("overlaps:      Also changing src/lib.rs (+1 more): released workspace 1111222233334444 (bot-1); reef diff -r vutsrqponmlk (+1 more change)"),
            "{text}"
        );
    }

    fn low_disk(idle: Option<&str>) -> DiskStatus {
        DiskStatus {
            level: "low".into(),
            reasons: vec!["free_below_floor".into()],
            volumes: vec![reef_client::json::DiskVolume {
                path: "/".into(),
                holds: vec!["workspaces".into(), "state".into()],
                total_bytes: 480 << 30,
                free_bytes: 18 << 30,
                purgeable_free_bytes: None,
                floor_bytes: 24 << 30,
                level: "low".into(),
            }],
            budget_bytes: 120 << 30,
            workspaces_bytes: 0,
            bases_bytes: 0,
            stores_bytes: 0,
            state_bytes: 0,
            reef_bytes: 0,
            largest_idle: idle.map(|id| reef_client::json::IdleWorkspace {
                workspace: id.into(),
                repo_id: "r".into(),
                owner: "bot".into(),
                bytes: 5 << 30,
                idle_since: None,
            }),
            stale_workspaces: 0,
        }
    }

    #[test]
    fn disk_advice_comes_in_order() {
        let ws = workspace("active", Some("active"));
        // Ok: nothing about the disk, and no disk keys in the JSON.
        let ok = DiskStatus {
            level: "ok".into(),
            reasons: Vec::new(),
            ..low_disk(None)
        };
        let mut v1_ws = v1::Workspace {
            id: ws.id.clone(),
            state: v1::WorkspaceState::Active.into(),
            disk: Some(Box::new(v1::WorkspaceDisk::default())),
            ..v1::Workspace::default()
        };
        v1_ws.lease = Some(v1::Lease {
            state: v1::LeaseState::Active.into(),
            ..v1::Lease::default()
        });
        let quiet = inside(&v1_ws, false, false, Some(&ok), None);
        let json = serde_json::to_value(&quiet).unwrap();
        assert!(
            json.get("disk").is_none() && json.get("disk_status").is_none(),
            "{json}"
        );
        // Low: the disk first, naming the idle workspace.
        let (hint, next) = advise_with_disk(&ws, false, false, Some(&low_disk(Some("idle1"))));
        assert!(
            hint.starts_with("The disk is nearly full (18 GiB free, floor 24 GiB)"),
            "{hint}"
        );
        assert_eq!(next, ["reef", "ws", "release", "idle1"]);
        let (_, next) = advise_with_disk(&ws, false, false, Some(&low_disk(None)));
        assert_eq!(next, ["reef", "ws", "list"]);
        // Divergence still comes first.
        let mut divergent = ws.clone();
        divergent.divergent = true;
        let (hint, _) = advise_with_disk(&divergent, false, false, Some(&low_disk(None)));
        assert!(hint.contains("divergent"), "{hint}");
        let loud = inside(&v1_ws, false, false, Some(&low_disk(None)), None);
        let json = serde_json::to_value(&loud).unwrap();
        assert_eq!(json["disk_status"]["level"], "low", "{json}");
        assert!(json.get("disk").is_some(), "{json}");
    }

    /// `reef here` hands the hold it read to the advice (R2.26 test 11).
    /// provider.rs checks the hold end to end on a workspace whose watch
    /// failed (#575), which keeps the step's `next` (#579).
    #[test]
    fn inside_passes_the_hold_to_next() {
        let ws = v1::Workspace {
            id: "0123456789abcdef".into(),
            state: v1::WorkspaceState::Active.into(),
            lease: Some(v1::Lease {
                state: v1::LeaseState::Active.into(),
                ..v1::Lease::default()
            }),
            ..v1::Workspace::default()
        };
        let held = serde_json::to_value(inside(&ws, false, true, None, None)).unwrap();
        assert_eq!(held["held"], true, "{held}");
        assert_eq!(held["next"], serde_json::json!([]), "{held}");
        assert!(
            held["hint"]
                .as_str()
                .unwrap()
                .contains("program that created"),
            "{held}"
        );
        let free = serde_json::to_value(inside(&ws, false, false, None, None)).unwrap();
        assert_eq!(
            free["next"],
            serde_json::json!(["reef", "ws", "release", "0123456789abcdef"]),
            "{free}"
        );
    }

    /// #579: a failed watch leaves the workspace working on the fallback
    /// timer, so it is a sentence in the hint and the step keeps `next`. A
    /// mark the agent must act on keeps `ws inspect` first.
    #[test]
    fn only_a_blocking_mark_comes_before_the_step() {
        let marked = |attention: v1::Attention| v1::Workspace {
            id: "0123456789abcdef".into(),
            state: v1::WorkspaceState::Active.into(),
            lease: Some(v1::Lease {
                state: v1::LeaseState::Active.into(),
                ..v1::Lease::default()
            }),
            changed_file_count: Some(3),
            step: v1::ChangeStep::Describe.into(),
            attention: attention.into(),
            ..v1::Workspace::default()
        };
        let lagging = inside(
            &marked(v1::Attention::WatchFailed),
            false,
            false,
            None,
            None,
        );
        assert_eq!(lagging.next, ["reef", "describe", "-m"]);
        assert!(
            lagging.hint.starts_with("3 files changed")
                && lagging.hint.contains("`watcher.fallback_interval`")
                && lagging.hint.contains("`reef ws snapshot` records it now"),
            "{}",
            lagging.hint
        );
        let blocked = inside(
            &marked(v1::Attention::UpperMissing),
            false,
            false,
            None,
            None,
        );
        assert_eq!(blocked.next, ["reef", "ws", "inspect", "0123456789abcdef"]);
        assert!(!blocked.hint.contains("fallback"), "{}", blocked.hint);
        // One that cannot be worked in is not told to snapshot.
        let mut expired = marked(v1::Attention::WatchFailed);
        expired.lease = None;
        let mut releasing = marked(v1::Attention::WatchFailed);
        releasing.state = v1::WorkspaceState::Releasing.into();
        for ws in [expired, releasing] {
            let gone = inside(&ws, false, false, None, None);
            assert!(!gone.hint.contains("fallback"), "{}", gone.hint);
        }
    }

    /// #432: a `warn` disk with an idle workspace to release told a change
    /// that needs a description only to release someone's workspace. The
    /// release is now a sentence in the hint, and the step keeps `next`.
    #[test]
    fn a_warn_disk_names_the_release_and_keeps_the_step() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let warn = DiskStatus {
            level: "warn".into(),
            reasons: vec!["free_near_floor".into()],
            ..low_disk(Some("idle1"))
        };
        let ws = stepped(Step::Describe, State::Draft, false);
        let (alone, step) = advise_with_disk(&ws, false, false, None);
        let (hint, next) = advise_with_disk(&ws, false, false, Some(&warn));
        assert_eq!(next, step, "{hint}");
        assert!(
            hint.starts_with("Free disk space is getting low (18 GiB free, floor 24 GiB)."),
            "{hint}"
        );
        assert!(
            hint.contains("idle1 (bot, 5.0 GiB); `reef ws release idle1` frees it"),
            "{hint}"
        );
        assert!(hint.ends_with(&alone), "{hint}");
        // At `work`, the step's own release, not the idle workspace's.
        let mut work = ws.clone();
        work.step = Some("work".into());
        let (hint, next) = advise_with_disk(&work, false, false, Some(&warn));
        assert_eq!(
            next,
            advise_with_disk(&work, false, false, None).1,
            "{hint}"
        );
        assert!(hint.contains("`reef ws release idle1` frees it"), "{hint}");
        // This workspace is the idle one: no sentence about it.
        let mut own = warn.clone();
        own.largest_idle
            .as_mut()
            .unwrap()
            .workspace
            .clone_from(&ws.id);
        let (hint, _) = advise_with_disk(&ws, false, false, Some(&own));
        assert!(!hint.contains("largest idle"), "{hint}");
    }

    /// #602: a store-missing workspace is told the store's build at
    /// `work` and beside the steps that may still build, nothing at the
    /// rest; once built, the move that mounts it; nothing about a store
    /// once something is at that store's mount.
    #[test]
    fn a_missing_store_names_its_build_then_its_mount() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let temp = tempfile::tempdir().unwrap();
        let store = |built: bool| MissingStore {
            name: "deps".into(),
            lockfile_hash: "ab".into(),
            mount: "vendor/deps".into(),
            commit_id: "c0ffee".into(),
            built,
        };
        let build = [
            "reef",
            "store",
            "build",
            "deps",
            "--repo",
            "fedcba9876543210",
            "--rev",
            "c0ffee",
        ];
        let mount = ["reef", "ws", "move", "0123456789abcdef", "--change", "@"];
        for (step, state, beside) in [
            (Step::Work, State::Draft, None),
            (Step::Describe, State::Draft, Some(true)),
            (Step::Revise, State::Declined, Some(true)),
            (Step::Land, State::Proposed, Some(false)),
            (Step::Done, State::Landed, Some(false)),
        ] {
            let mut ws = stepped(step, state, false);
            let alone = advise_with_disk(&ws, false, false, None);
            ws.path = temp.path().display().to_string();
            ws.attention = reef_client::json::AttentionMark::of(v1::Attention::StoreMissing.into());
            ws.missing_stores = vec![store(false)];
            let (hint, next) = advise_with_disk(&ws, false, false, None);
            match beside {
                None => {
                    assert_eq!(next, build, "{hint}");
                    assert!(
                        hint.starts_with("No build of store deps for this lockfile, so vendor/deps is not mounted"),
                        "{hint}"
                    );
                }
                Some(beside) => {
                    assert_eq!(next, alone.1, "{step:?}: {hint}");
                    assert_eq!(
                        hint.contains("`reef store build deps --repo fedcba9876543210 --rev c0ffee` builds deps."),
                        beside,
                        "{step:?}: {hint}"
                    );
                }
            }
        }
        let mut ws = stepped(Step::Work, State::Draft, false);
        let alone = advise_with_disk(&ws, false, false, None);
        ws.path = temp.path().display().to_string();
        ws.attention = reef_client::json::AttentionMark::of(v1::Attention::StoreMissing.into());
        ws.missing_stores = vec![store(true)];
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        assert_eq!(next, mount, "{hint}");
        assert!(
            hint.contains("Store deps now has a build for this lockfile"),
            "{hint}"
        );
        // #615: one missing store with the agent's own copy gives the
        // step's own `next`.
        std::fs::create_dir_all(temp.path().join("vendor/deps")).unwrap();
        assert_eq!(advise_with_disk(&ws, false, false, None), alone);
    }

    /// #615: with two built missing stores and the agent's own copy at
    /// one mount, `reef here` withholds advice only for that store: a
    /// move mounts the other and leaves the copy alone.
    #[test]
    fn a_move_mounts_the_missing_stores_without_the_agents_own_copy() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let temp = tempfile::tempdir().unwrap();
        let store = |name: &str, mount: &str| MissingStore {
            name: name.into(),
            lockfile_hash: "ab".into(),
            mount: mount.into(),
            commit_id: "c0ffee".into(),
            built: true,
        };
        let mut ws = stepped(Step::Work, State::Draft, false);
        ws.path = temp.path().display().to_string();
        ws.backend = "copy".into();
        ws.attention = reef_client::json::AttentionMark::of(v1::Attention::StoreMissing.into());
        ws.missing_stores = vec![store("deps", "vendor/deps"), store("tools", "tools")];
        std::fs::create_dir_all(temp.path().join("tools")).unwrap();
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        assert_eq!(
            next,
            ["reef", "ws", "move", "0123456789abcdef", "--change", "@"],
            "{hint}"
        );
        assert!(
            hint.contains("Store deps now has a build for this lockfile"),
            "{hint}"
        );
        assert!(!hint.contains("tools"), "{hint}");
    }

    /// A `store-missing` workspace at `work` with one built store `deps`,
    /// mounted at `vendor/deps`, whose directory is `temp`.
    fn blocked_workspace(temp: &Path, backend: &str) -> Workspace {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let mut ws = stepped(Step::Work, State::Draft, false);
        ws.path = temp.display().to_string();
        ws.backend = backend.into();
        ws.attention = reef_client::json::AttentionMark::of(v1::Attention::StoreMissing.into());
        ws.missing_stores = vec![MissingStore {
            name: "deps".into(),
            lockfile_hash: "ab".into(),
            mount: "vendor/deps".into(),
            commit_id: "c0ffee".into(),
            built: true,
        }];
        ws
    }

    /// #623: a built store whose mount has a regular file as an ancestor
    /// cannot be mounted by a move; the advice names the file and does not
    /// make the move `next`.
    #[test]
    fn a_built_store_under_a_file_ancestor_names_the_blocking_path() {
        let temp = tempfile::tempdir().unwrap();
        let ws = blocked_workspace(temp.path(), "copy");
        std::fs::write(temp.path().join("vendor"), "not a directory").unwrap();
        let blocking = temp.path().join("vendor").display().to_string();
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        assert_eq!(
            next,
            ["reef", "ws", "release", "0123456789abcdef"],
            "{hint}"
        );
        assert!(
            hint.contains(&format!(
                "Store deps now has a build for this lockfile, but its mount vendor/deps is blocked: {blocking} is a file or a symlink, not a directory. Move or remove {blocking}, then run `reef ws move 0123456789abcdef --change @`."
            )),
            "{hint}"
        );
    }

    /// #623: a symlink to a directory is not a real directory and blocks
    /// the mount too, as the daemon's `checked_path` decides it.
    #[test]
    fn a_built_store_under_a_symlink_ancestor_names_the_blocking_path() {
        let temp = tempfile::tempdir().unwrap();
        let ws = blocked_workspace(temp.path(), "copy");
        // Something at `vendor/deps` through the link is not the agent's
        // own install: the link blocks the mount before it.
        std::fs::create_dir_all(temp.path().join("real/deps")).unwrap();
        std::os::unix::fs::symlink("real", temp.path().join("vendor")).unwrap();
        let blocking = temp.path().join("vendor").display().to_string();
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        assert_eq!(
            next,
            ["reef", "ws", "release", "0123456789abcdef"],
            "{hint}"
        );
        assert!(
            hint.contains(&format!(
                "Store deps now has a build for this lockfile, but its mount vendor/deps is blocked: {blocking} is a file or a symlink, not a directory. Move or remove {blocking}, then run `reef ws move 0123456789abcdef --change @`."
            )),
            "{hint}"
        );
    }

    /// #623: with one blocked built store and one that can mount, the move
    /// leads for the mountable store alone and a sentence names the
    /// blocked one; after that move only the blocked advice remains, so
    /// nothing loops.
    #[test]
    fn a_blocked_store_is_left_out_of_a_move_that_mounts_another() {
        let temp = tempfile::tempdir().unwrap();
        let mut ws = blocked_workspace(temp.path(), "copy");
        ws.missing_stores.push(MissingStore {
            name: "tools".into(),
            lockfile_hash: "cd".into(),
            mount: "local/tools".into(),
            commit_id: "c0ffee".into(),
            built: true,
        });
        std::fs::write(temp.path().join("vendor"), "not a directory").unwrap();
        let blocking = temp.path().join("vendor").display().to_string();
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        assert_eq!(
            next,
            ["reef", "ws", "move", "0123456789abcdef", "--change", "@"],
            "{hint}"
        );
        assert!(
            hint.contains("Store tools now has a build for this lockfile; `reef ws move 0123456789abcdef --change @` mounts it at local/tools."),
            "{hint}"
        );
        assert!(
            !hint.contains("Store deps now has a build for this lockfile;"),
            "{hint}"
        );
        assert!(
            hint.contains(&format!(
                "Store deps now has a build for this lockfile, but its mount vendor/deps is blocked: {blocking} is a file or a symlink, not a directory. Move or remove {blocking}, then run `reef ws move 0123456789abcdef --change @`."
            )),
            "{hint}"
        );
        ws.missing_stores.retain(|store| store.name == "deps");
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        assert_eq!(
            next,
            ["reef", "ws", "release", "0123456789abcdef"],
            "{hint}"
        );
        assert!(
            hint.contains(&format!(
                "its mount vendor/deps is blocked: {blocking} is a file or a symlink, not a directory"
            )),
            "{hint}"
        );
        assert!(!hint.contains("tools"), "{hint}");
    }

    /// The blocked-unbuilt sentence for store `name` at `mount` in the
    /// `blocked_workspace` fixture, blocked by `path`.
    fn blocked_unbuilt_sentence(name: &str, mount: &str, path: &str, skip_missing: bool) -> String {
        let move_cmd = if skip_missing {
            "reef ws move 0123456789abcdef --change @ --skip-missing-stores"
        } else {
            "reef ws move 0123456789abcdef --change @"
        };
        format!(
            "{path} is a file or a symlink, not a directory, and blocks the mount {mount} of store {name}, which has no build for this lockfile. Move or remove {path} (if the repository tracks it, your change will delete it), then run `reef ws snapshot`, `reef store build {name} --repo fedcba9876543210 --rev 01`, and `{move_cmd}`."
        )
    }

    /// #629: an unbuilt store under a file ancestor cannot be built from
    /// its commit (a tracked blocker stays there), so the build is never
    /// `next`; the blocking path comes first and the steps that work once
    /// it is gone follow.
    #[test]
    fn a_blocked_unbuilt_store_names_the_blocking_path_first_and_does_not_build_next() {
        let temp = tempfile::tempdir().unwrap();
        let mut ws = blocked_workspace(temp.path(), "copy");
        ws.missing_stores[0].built = false;
        std::fs::write(temp.path().join("vendor"), "not a directory").unwrap();
        let blocking = temp.path().join("vendor").display().to_string();
        let sentence = blocked_unbuilt_sentence("deps", "vendor/deps", &blocking, false);
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        assert_eq!(
            next,
            ["reef", "ws", "release", "0123456789abcdef"],
            "{hint}"
        );
        assert!(hint.ends_with(&sentence), "{hint}");
        assert!(!hint.contains("No build of store deps"), "{hint}");
    }

    /// #629: a blocked unbuilt store beside an unblocked unbuilt one keeps
    /// today's build advice as the lead for the unblocked store alone; the
    /// blocked store's sentence follows.
    #[test]
    fn a_blocked_unbuilt_store_follows_the_build_of_an_unblocked_one() {
        let temp = tempfile::tempdir().unwrap();
        let mut ws = blocked_workspace(temp.path(), "copy");
        ws.missing_stores[0].built = false;
        ws.missing_stores.push(MissingStore {
            name: "tools".into(),
            lockfile_hash: "cd".into(),
            mount: "local/tools".into(),
            commit_id: "beef".into(),
            built: false,
        });
        std::fs::write(temp.path().join("vendor"), "not a directory").unwrap();
        let blocking = temp.path().join("vendor").display().to_string();
        let sentence = blocked_unbuilt_sentence("deps", "vendor/deps", &blocking, true);
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        assert_eq!(
            next,
            [
                "reef",
                "store",
                "build",
                "tools",
                "--repo",
                "fedcba9876543210",
                "--rev",
                "beef"
            ],
            "{hint}"
        );
        let build = hint
            .find("No build of store tools for this lockfile, so local/tools is not mounted")
            .unwrap_or_else(|| panic!("{hint}"));
        let blocked = hint.find(&sentence).unwrap_or_else(|| panic!("{hint}"));
        assert!(build < blocked, "{hint}");
        assert!(!hint.contains("No build of store deps"), "{hint}");
        assert!(!hint.contains("No build of stores deps, tools"), "{hint}");
    }

    /// #629: a blocked unbuilt store beside a built mountable one leaves
    /// #627's move advice for the built store as the lead; the blocked
    /// unbuilt store's sentence follows.
    #[test]
    fn a_blocked_unbuilt_store_follows_the_move_of_a_built_one() {
        let temp = tempfile::tempdir().unwrap();
        let mut ws = blocked_workspace(temp.path(), "copy");
        ws.missing_stores[0].built = false;
        ws.missing_stores.push(MissingStore {
            name: "tools".into(),
            lockfile_hash: "cd".into(),
            mount: "local/tools".into(),
            commit_id: "c0ffee".into(),
            built: true,
        });
        std::fs::write(temp.path().join("vendor"), "not a directory").unwrap();
        let blocking = temp.path().join("vendor").display().to_string();
        let sentence = blocked_unbuilt_sentence("deps", "vendor/deps", &blocking, false);
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        assert_eq!(
            next,
            [
                "reef",
                "ws",
                "move",
                "0123456789abcdef",
                "--change",
                "@",
                "--skip-missing-stores"
            ],
            "{hint}"
        );
        let build = hint.find("Store tools now has a build for this lockfile; `reef ws move 0123456789abcdef --change @ --skip-missing-stores` mounts it at local/tools.").unwrap_or_else(|| panic!("{hint}"));
        let blocked = hint.find(&sentence).unwrap_or_else(|| panic!("{hint}"));
        assert!(build < blocked, "{hint}");
        assert!(!hint.contains("No build of store deps"), "{hint}");
    }

    /// #629 review 3: an unblocked unbuilt store beside a blocked built
    /// one has no build `next` and no lead; the sentence names the blocking
    /// path and removal first, then one sequence that snapshots, builds each
    /// unbuilt store from the workspace's change and moves them all. A
    /// mountable built store is mounted by that move with no sentence of
    /// its own.
    #[test]
    fn an_unblocked_unbuilt_store_beside_a_blocked_built_one_has_no_build_next() {
        let temp = tempfile::tempdir().unwrap();
        let mut ws = blocked_workspace(temp.path(), "copy");
        ws.missing_stores = vec![
            MissingStore {
                name: "deps".into(),
                lockfile_hash: "ab".into(),
                mount: "vendor/deps".into(),
                commit_id: "c0ffee".into(),
                built: true,
            },
            MissingStore {
                name: "tools".into(),
                lockfile_hash: "cd".into(),
                mount: "local/tools".into(),
                commit_id: "beef".into(),
                built: false,
            },
            MissingStore {
                name: "web".into(),
                lockfile_hash: "ef".into(),
                mount: "other/web".into(),
                commit_id: "cafe".into(),
                built: true,
            },
        ];
        std::fs::write(temp.path().join("vendor"), "not a directory").unwrap();
        let blocking = temp.path().join("vendor").display().to_string();
        let sentence = format!(
            "Store deps now has a build for this lockfile, but its mount vendor/deps is blocked: {blocking} is a file or a symlink, not a directory. Move or remove {blocking}. Then run `reef ws snapshot`, then `reef store build tools --repo fedcba9876543210 --rev 01`, then `reef ws move 0123456789abcdef --change @`, which mounts them all."
        );
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        assert_eq!(
            next,
            ["reef", "ws", "release", "0123456789abcdef"],
            "{hint}"
        );
        assert!(hint.ends_with(&sentence), "{hint}");
        assert!(!hint.contains("No build of store"), "{hint}");
        assert!(!hint.contains("web"), "{hint}");
        assert!(!hint.contains("  "), "{hint}");
    }

    /// #629 review: every mix of blocked, mountable and own-install stores,
    /// built and unbuilt, names only moves that succeed when reached, adds
    /// `--skip-missing-stores` while any unbuilt store remains, and warns
    /// once about the overlay move's ignored-file deletion.
    #[test]
    #[expect(clippy::too_many_lines, reason = "one table of store-mix cases")]
    fn blocked_and_unbuilt_store_mixes_name_only_working_moves() {
        #[derive(Clone, Copy)]
        struct MixCase {
            name: &'static str,
            backend: &'static str,
            stores: &'static [(&'static str, &'static str, bool)],
            files: &'static [&'static str],
            dirs: &'static [&'static str],
            next: &'static [&'static str],
            contains: &'static [&'static str],
            absent: &'static [&'static str],
            overlay: usize,
            once: &'static [&'static str],
        }
        let base = MixCase {
            name: "",
            backend: "copy",
            stores: &[],
            files: &[],
            dirs: &[],
            next: &[],
            contains: &[],
            absent: &[],
            overlay: 0,
            once: &[],
        };
        let cases = [
            MixCase {
                name: "two blocked unbuilt",
                backend: "copy",
                stores: &[
                    ("deps", "vendor/deps", false),
                    ("tools", "local/tools", false),
                ],
                files: &["vendor", "local"],
                dirs: &[],
                next: &["reef", "ws", "release", "0123456789abcdef"],
                contains: &[
                    "blocks the mount vendor/deps of store deps, which has no build for this lockfile",
                    "blocks the mount local/tools of store tools, which has no build for this lockfile",
                    "reef store build deps --repo fedcba9876543210 --rev 01`, and `reef ws move 0123456789abcdef --change @ --skip-missing-stores`.",
                    "reef store build tools --repo fedcba9876543210 --rev 01`, and `reef ws move 0123456789abcdef --change @ --skip-missing-stores`.",
                    "(if the repository tracks it, your change will delete it)",
                ],
                absent: &["No build of store"],
                overlay: 0,
                ..base
            },
            MixCase {
                name: "blocked built beside blocked unbuilt",
                backend: "copy",
                stores: &[
                    ("deps", "vendor/deps", false),
                    ("tools", "local/tools", true),
                ],
                files: &["vendor", "local"],
                dirs: &[],
                next: &["reef", "ws", "release", "0123456789abcdef"],
                contains: &[
                    "blocks the mount vendor/deps of store deps, which has no build for this lockfile",
                    "(if the repository tracks it, your change will delete it)",
                    "Store tools now has a build for this lockfile, but its mount local/tools is blocked:",
                    "Then run `reef ws snapshot`, then `reef store build deps --repo fedcba9876543210 --rev 01`, then `reef ws move 0123456789abcdef --change @`, which mounts them all.",
                ],
                absent: &["No build of store"],
                once: &[
                    "reef ws snapshot",
                    "reef store build deps",
                    "reef ws move 0123456789abcdef --change @",
                ],
                overlay: 0,
            },
            MixCase {
                name: "blocked built beside unblocked unbuilt",
                backend: "copy",
                stores: &[
                    ("deps", "vendor/deps", true),
                    ("tools", "local/tools", false),
                ],
                files: &["vendor"],
                dirs: &[],
                next: &["reef", "ws", "release", "0123456789abcdef"],
                contains: &[
                    "Store deps now has a build for this lockfile, but its mount vendor/deps is blocked:",
                    "Then run `reef ws snapshot`, then `reef store build tools --repo fedcba9876543210 --rev 01`, then `reef ws move 0123456789abcdef --change @`, which mounts them all.",
                ],
                absent: &["No build of store"],
                once: &[
                    "reef ws snapshot",
                    "reef store build tools",
                    "reef ws move 0123456789abcdef --change @",
                ],
                overlay: 0,
            },
            MixCase {
                name: "own-install unbuilt beside blocked built and unblocked unbuilt",
                backend: "copy",
                stores: &[
                    ("deps", "vendor/deps", true),
                    ("tools", "local/tools", false),
                    ("web", "other/web", false),
                ],
                files: &["vendor"],
                dirs: &["other/web"],
                next: &["reef", "ws", "release", "0123456789abcdef"],
                contains: &[
                    "Store deps now has a build for this lockfile, but its mount vendor/deps is blocked:",
                    "Then run `reef ws snapshot`, then `reef store build tools --repo fedcba9876543210 --rev 01`, then `reef ws move 0123456789abcdef --change @ --skip-missing-stores`, which mounts them all.",
                ],
                absent: &["No build of store", "web", "other/web"],
                once: &[
                    "reef ws snapshot",
                    "reef store build tools",
                    "reef ws move 0123456789abcdef --change @ --skip-missing-stores",
                ],
                overlay: 0,
            },
            MixCase {
                name: "blocked built beside unblocked unbuilt on overlayfs",
                backend: "overlayfs",
                stores: &[
                    ("deps", "vendor/deps", true),
                    ("tools", "local/tools", false),
                ],
                files: &["vendor"],
                dirs: &[],
                next: &["reef", "ws", "release", "0123456789abcdef"],
                contains: &[
                    "Store deps now has a build for this lockfile, but its mount vendor/deps is blocked:",
                    "Then run `reef ws snapshot`, then `reef store build tools --repo fedcba9876543210 --rev 01`, then `reef ws move 0123456789abcdef --change @`, which mounts them all.",
                    "On overlayfs, the move also deletes ignored files (build output, .env): copy out what you need first.",
                ],
                absent: &["No build of store"],
                once: &[
                    "reef ws snapshot",
                    "reef store build tools",
                    "reef ws move 0123456789abcdef --change @",
                    "ignored files",
                ],
                overlay: 1,
            },
            MixCase {
                name: "own-install unbuilt beside built mountable",
                backend: "copy",
                stores: &[
                    ("deps", "vendor/deps", false),
                    ("tools", "local/tools", true),
                ],
                files: &[],
                dirs: &["vendor/deps"],
                next: &[
                    "reef",
                    "ws",
                    "move",
                    "0123456789abcdef",
                    "--change",
                    "@",
                    "--skip-missing-stores",
                ],
                contains: &[
                    "Store tools now has a build for this lockfile; `reef ws move 0123456789abcdef --change @ --skip-missing-stores` mounts it at local/tools.",
                ],
                absent: &["deps", "No build of store", "blocked"],
                overlay: 0,
                ..base
            },
            MixCase {
                name: "own-install unbuilt beside blocked built",
                backend: "copy",
                stores: &[
                    ("deps", "vendor/deps", false),
                    ("tools", "local/tools", true),
                ],
                files: &["local"],
                dirs: &["vendor/deps"],
                next: &["reef", "ws", "release", "0123456789abcdef"],
                contains: &[
                    "Store tools now has a build for this lockfile, but its mount local/tools is blocked:",
                    "then run `reef ws move 0123456789abcdef --change @ --skip-missing-stores`.",
                ],
                absent: &["deps", "No build of store"],
                overlay: 0,
                ..base
            },
            MixCase {
                name: "own-install built beside built mountable",
                backend: "copy",
                stores: &[
                    ("deps", "vendor/deps", true),
                    ("tools", "local/tools", true),
                ],
                files: &[],
                dirs: &["vendor/deps"],
                next: &["reef", "ws", "move", "0123456789abcdef", "--change", "@"],
                contains: &[
                    "Store tools now has a build for this lockfile; `reef ws move 0123456789abcdef --change @` mounts it at local/tools.",
                ],
                absent: &["deps", "--skip-missing-stores"],
                overlay: 0,
                ..base
            },
            MixCase {
                name: "own-install unbuilt alone",
                backend: "copy",
                stores: &[("deps", "vendor/deps", false)],
                files: &[],
                dirs: &["vendor/deps"],
                next: &["reef", "ws", "release", "0123456789abcdef"],
                contains: &[],
                absent: &["deps", "No build of store", "blocked", "reef ws move"],
                overlay: 0,
                ..base
            },
            MixCase {
                name: "blocked unbuilt alone on overlayfs",
                backend: "overlayfs",
                stores: &[("deps", "vendor/deps", false)],
                files: &["vendor"],
                dirs: &[],
                next: &["reef", "ws", "release", "0123456789abcdef"],
                contains: &[
                    "blocks the mount vendor/deps of store deps, which has no build for this lockfile",
                    "reef store build deps --repo fedcba9876543210 --rev 01`, and `reef ws move 0123456789abcdef --change @`.",
                    "On overlayfs, the move also deletes ignored files (build output, .env): copy out what you need first.",
                ],
                absent: &["--skip-missing-stores"],
                overlay: 1,
                ..base
            },
            MixCase {
                name: "blocked unbuilt alone on fuse-overlayfs",
                backend: "fuse-overlayfs",
                stores: &[("deps", "vendor/deps", false)],
                files: &["vendor"],
                dirs: &[],
                next: &["reef", "ws", "release", "0123456789abcdef"],
                contains: &[
                    "blocks the mount vendor/deps of store deps, which has no build for this lockfile",
                    "On fuse-overlayfs, the move also deletes ignored files (build output, .env): copy out what you need first.",
                ],
                absent: &[],
                overlay: 1,
                ..base
            },
            MixCase {
                name: "blocked unbuilt beside built mountable on overlayfs",
                backend: "overlayfs",
                stores: &[
                    ("deps", "vendor/deps", false),
                    ("tools", "local/tools", true),
                ],
                files: &["vendor"],
                dirs: &[],
                next: &["reef", "ws", "release", "0123456789abcdef"],
                contains: &[
                    "Store tools now has a build for this lockfile; `reef ws move 0123456789abcdef --change @ --skip-missing-stores` mounts it at local/tools.",
                    "blocks the mount vendor/deps of store deps, which has no build for this lockfile",
                    "On overlayfs, the move also deletes ignored files (build output, .env): copy out what you need first.",
                ],
                absent: &[],
                overlay: 1,
                ..base
            },
            MixCase {
                name: "blocked unbuilt beside unblocked unbuilt on overlayfs",
                backend: "overlayfs",
                stores: &[
                    ("deps", "vendor/deps", false),
                    ("tools", "local/tools", false),
                ],
                files: &["vendor"],
                dirs: &[],
                next: &[
                    "reef",
                    "store",
                    "build",
                    "tools",
                    "--repo",
                    "fedcba9876543210",
                    "--rev",
                    "beef",
                ],
                contains: &[
                    "No build of store tools for this lockfile, so local/tools is not mounted",
                    "reef ws move 0123456789abcdef --change @ --skip-missing-stores",
                    "reef store build deps --repo fedcba9876543210 --rev 01`, and `reef ws move 0123456789abcdef --change @ --skip-missing-stores`.",
                    "On overlayfs, the move also deletes ignored files (build output, .env): copy out what you need first.",
                ],
                absent: &["No build of store deps"],
                overlay: 1,
                ..base
            },
            MixCase {
                name: "unblocked unbuilt beside own-install unbuilt",
                backend: "copy",
                stores: &[
                    ("deps", "vendor/deps", false),
                    ("tools", "local/tools", false),
                ],
                files: &[],
                dirs: &["vendor/deps"],
                next: &[
                    "reef",
                    "store",
                    "build",
                    "tools",
                    "--repo",
                    "fedcba9876543210",
                    "--rev",
                    "beef",
                ],
                contains: &[
                    "No build of store tools for this lockfile, so local/tools is not mounted",
                    "`reef ws move 0123456789abcdef --change @ --skip-missing-stores`",
                ],
                absent: &["deps", "No build of store deps"],
                overlay: 0,
                ..base
            },
        ];
        for case in cases {
            let temp = tempfile::tempdir().unwrap();
            for file in case.files {
                std::fs::write(temp.path().join(file), "not a directory").unwrap();
            }
            for dir in case.dirs {
                std::fs::create_dir_all(temp.path().join(dir)).unwrap();
            }
            let mut ws = stepped(v1::ChangeStep::Work, v1::LifecycleState::Draft, false);
            ws.path = temp.path().display().to_string();
            ws.backend = case.backend.into();
            ws.attention = reef_client::json::AttentionMark::of(v1::Attention::StoreMissing.into());
            ws.missing_stores = case
                .stores
                .iter()
                .map(|(name, mount, built)| MissingStore {
                    name: (*name).into(),
                    lockfile_hash: if *name == "deps" {
                        "ab".into()
                    } else {
                        "cd".into()
                    },
                    mount: (*mount).into(),
                    commit_id: if *name == "deps" {
                        "c0ffee".into()
                    } else {
                        "beef".into()
                    },
                    built: *built,
                })
                .collect();
            let (hint, next) = advise_with_disk(&ws, false, false, None);
            let next: Vec<&str> = next.iter().map(String::as_str).collect();
            assert_eq!(next, case.next, "{}: {hint}", case.name);
            for expected in case.contains {
                assert!(
                    hint.contains(expected),
                    "{}: missing {expected:?}: {hint}",
                    case.name
                );
            }
            for unexpected in case.absent {
                assert!(
                    !hint.contains(unexpected),
                    "{}: unexpected {unexpected:?}: {hint}",
                    case.name
                );
            }
            assert_eq!(
                hint.matches("ignored files").count(),
                case.overlay,
                "{}: {hint}",
                case.name
            );
            for once in case.once {
                assert_eq!(
                    hint.matches(once).count(),
                    1,
                    "{}: {once:?} not exactly once: {hint}",
                    case.name
                );
            }
            assert!(!hint.contains("  "), "{}: two spaces: {hint}", case.name);
        }
    }

    /// #623 review: an unbuilt store whose agent's own copy sits at its
    /// mount through a symlink ancestor gets the step's advice, not a
    /// build that the same symlink would fail.
    #[test]
    fn an_unbuilt_store_with_its_own_install_through_a_symlink_gets_no_build_advice() {
        let temp = tempfile::tempdir().unwrap();
        let mut ws = blocked_workspace(temp.path(), "copy");
        ws.missing_stores[0].built = false;
        std::fs::create_dir_all(temp.path().join("real/deps")).unwrap();
        std::os::unix::fs::symlink("real", temp.path().join("vendor")).unwrap();
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        assert_eq!(
            next,
            ["reef", "ws", "release", "0123456789abcdef"],
            "{hint}"
        );
        assert!(!hint.contains("No build of store"), "{hint}");
        assert!(!hint.contains("reef store build"), "{hint}");
    }

    /// #608 review: a store-missing workspace whose mounted store's
    /// lockfile changed is sent to `ws inspect`, as a
    /// `store-hash-mismatch` one is.
    #[test]
    fn a_changed_lockfile_beside_a_missing_store_blocks() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let temp = tempfile::tempdir().unwrap();
        for step in [Step::Work, Step::Describe] {
            let mut ws = stepped(step, State::Draft, false);
            ws.path = temp.path().display().to_string();
            ws.attention = reef_client::json::AttentionMark::of(v1::Attention::StoreMissing.into());
            ws.missing_stores = vec![MissingStore {
                name: "tools".into(),
                lockfile_hash: "ab".into(),
                mount: "tools".into(),
                commit_id: "c0ffee".into(),
                built: false,
            }];
            ws.stores = vec![reef_client::json::MountedStore {
                name: "deps".into(),
                lockfile_hash: "cd".into(),
                mount: "vendor/deps".into(),
                mode: "symlink".into(),
                verified: false,
            }];
            let (hint, next) = advise_with_disk(&ws, false, false, None);
            assert_eq!(
                next,
                ["reef", "ws", "inspect", "0123456789abcdef"],
                "{step:?}: {hint}"
            );
        }
    }

    /// A mounted store named `name` at `mount`, `verified` or not.
    fn mounted(name: &str, mount: &str, verified: bool) -> reef_client::json::MountedStore {
        reef_client::json::MountedStore {
            name: name.into(),
            lockfile_hash: "ab".into(),
            mount: mount.into(),
            mode: "symlink".into(),
            verified,
        }
    }

    /// #634: a `resolve` step whose only block is `store-hash-mismatch`
    /// gets the conflict advice first, then a sentence naming each store
    /// whose lockfile no longer matches.
    #[test]
    fn a_store_mismatch_yields_to_a_conflict() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let mut ws = stepped(Step::Resolve, State::Draft, false);
        ws.attention =
            reef_client::json::AttentionMark::of(v1::Attention::StoreHashMismatch.into());
        ws.stores = vec![
            mounted("deps", "vendor/deps", false),
            mounted("tools", "local/tools", true),
            mounted("web", "other/web", false),
        ];
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        assert_eq!(next, ["reef", "conflict", "show", "--hunks"], "{hint}");
        assert!(
            hint.starts_with(
                "Its change has conflicts in 2 files; `reef conflict show --hunks` shows each side"
            ),
            "{hint}"
        );
        assert!(
            hint.ends_with(
                "The lockfiles no longer match mounted stores deps, web; `reef here` gives its next step once the conflict is resolved."
            ),
            "{hint}"
        );
        assert!(!hint.contains("tools"), "{hint}");
    }

    /// #634: `ask` with only an unverified store keeps the "Do not edit"
    /// hint, then names the store.
    #[test]
    fn an_unverified_store_yields_to_ask() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let mut ws = stepped(Step::Ask, State::Draft, false);
        ws.stores = vec![mounted("deps", "vendor/deps", false)];
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        assert!(hint.contains("Do not edit the conflicted files"), "{hint}");
        assert!(hint.contains("waits for a person"), "{hint}");
        assert_eq!(next[..4], ["reef", "ask", "--reason", "conflict"], "{hint}");
        assert!(
            hint.ends_with(
                "The lockfile no longer matches mounted store deps; `reef here` gives its next step once the conflict is resolved."
            ),
            "{hint}"
        );
    }

    /// #634: another blocking mark beside a store mismatch still sends the
    /// workspace to `ws inspect` at `resolve`, unchanged.
    #[test]
    fn another_blocking_mark_still_comes_before_resolve() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let mut ws = stepped(Step::Resolve, State::Draft, false);
        ws.attention =
            reef_client::json::AttentionMark::of(v1::Attention::FinalSnapshotFailed.into());
        ws.stores = vec![mounted("deps", "vendor/deps", false)];
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        assert_eq!(hint, "It needs attention; inspect it before going on.");
        assert_eq!(next, ["reef", "ws", "inspect", "0123456789abcdef"]);
        // A `Detailed` mark with no missing stores still blocks too.
        ws.attention = reef_client::json::AttentionMark::of(v1::Attention::StoreMissing.into());
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        assert_eq!(hint, "It needs attention; inspect it before going on.");
        assert_eq!(next, ["reef", "ws", "inspect", "0123456789abcdef"]);
    }

    /// #646: at `work` and `describe`, a store mismatch that is the only
    /// block makes the move that remounts the store `next`, and names each
    /// mismatched store's build for its new lockfile in order, as what the
    /// move asks for if a build is missing, instead of `ws inspect`.
    /// Checked with the mark over several stores and with only an
    /// unverified store.
    #[test]
    fn a_store_mismatch_moves_and_names_the_build() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let build_deps = [
            "reef",
            "store",
            "build",
            "deps",
            "--repo",
            "fedcba9876543210",
            "--rev",
            "c0ffee",
        ];
        let build_web = [
            "reef",
            "store",
            "build",
            "web",
            "--repo",
            "fedcba9876543210",
            "--rev",
            "c0ffee",
        ];
        for step in [Step::Work, Step::Describe] {
            let mut marked = stepped(step, State::Draft, false);
            marked.commit_id = "c0ffee".into();
            marked.attention =
                reef_client::json::AttentionMark::of(v1::Attention::StoreHashMismatch.into());
            marked.stores = vec![
                mounted("deps", "vendor/deps", false),
                mounted("tools", "local/tools", true),
                mounted("web", "other/web", false),
            ];
            let (hint, next) = advise_with_disk(&marked, false, false, None);
            assert_eq!(
                next,
                ["reef", "ws", "move", "0123456789abcdef", "--change", "@"],
                "{step:?}: {hint}"
            );
            assert_eq!(
                hint,
                format!(
                    "The lockfiles no longer match mounted stores deps, web; `reef ws move 0123456789abcdef --change @` remounts them, and if a store has no build for its new lockfile yet, the move names `{}` for deps, then `{}` for web.",
                    build_deps.join(" "),
                    build_web.join(" "),
                ),
                "{step:?}"
            );

            let mut unverified = stepped(step, State::Draft, false);
            unverified.commit_id = "c0ffee".into();
            unverified.stores = vec![
                mounted("deps", "vendor/deps", false),
                mounted("tools", "local/tools", true),
            ];
            let (hint, next) = advise_with_disk(&unverified, false, false, None);
            assert_eq!(
                next,
                ["reef", "ws", "move", "0123456789abcdef", "--change", "@"],
                "{step:?}: {hint}"
            );
            assert_eq!(
                hint,
                format!(
                    "The lockfile no longer matches mounted store deps; `reef ws move 0123456789abcdef --change @` remounts it, and if its new lockfile has no build yet, the move names `{}`.",
                    build_deps.join(" "),
                ),
                "{step:?}"
            );
        }
    }

    /// #653: a sole store mismatch takes a `low` disk's release first, as
    /// a missing store does, on every backend and at `work` and `describe`,
    /// whether the mismatch comes from the mark or only an unverified
    /// store.
    #[test]
    fn a_low_disk_releases_before_a_store_mismatchs_move() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        for backend in ["apfs", "overlayfs"] {
            for step in [Step::Work, Step::Describe] {
                for marked in [true, false] {
                    let mut ws = stepped(step, State::Draft, false);
                    ws.commit_id = "c0ffee".into();
                    ws.backend = backend.into();
                    if marked {
                        ws.attention = reef_client::json::AttentionMark::of(
                            v1::Attention::StoreHashMismatch.into(),
                        );
                    }
                    ws.stores = vec![mounted("deps", "vendor/deps", false)];
                    let (hint, next) =
                        advise_with_disk(&ws, false, false, Some(&low_disk(Some("idle1"))));
                    assert_eq!(
                        next,
                        ["reef", "ws", "release", "idle1"],
                        "{backend} {step:?} marked={marked}: {hint}"
                    );
                    assert!(
                        hint.starts_with(
                            "The disk is nearly full (18 GiB free, floor 24 GiB): new workspaces are refused."
                        ),
                        "{backend} {step:?} marked={marked}: {hint}"
                    );
                    assert!(
                        hint.ends_with(
                            "The lockfile no longer matches mounted store deps; `reef here` gives the move that remounts it once space is freed."
                        ),
                        "{backend} {step:?} marked={marked}: {hint}"
                    );
                }
            }
        }
    }

    /// #653: a `warn` disk's sentence comes before a sole store mismatch's
    /// advice and leaves `next` as it was without a disk, on every backend
    /// and at `work` and `describe`.
    #[test]
    fn a_warn_disk_prefixes_a_store_mismatchs_advice() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let warn = DiskStatus {
            level: "warn".into(),
            reasons: vec!["free_near_floor".into()],
            ..low_disk(Some("idle1"))
        };
        for backend in ["apfs", "overlayfs"] {
            for step in [Step::Work, Step::Describe] {
                for marked in [true, false] {
                    let mut ws = stepped(step, State::Draft, false);
                    ws.commit_id = "c0ffee".into();
                    ws.backend = backend.into();
                    if marked {
                        ws.attention = reef_client::json::AttentionMark::of(
                            v1::Attention::StoreHashMismatch.into(),
                        );
                    }
                    ws.stores = vec![mounted("deps", "vendor/deps", false)];
                    let alone = advise_with_disk(&ws, false, false, None);
                    let (hint, next) = advise_with_disk(&ws, false, false, Some(&warn));
                    assert_eq!(next, alone.1, "{backend} {step:?} marked={marked}: {hint}");
                    assert!(
                        hint.starts_with(
                            "Free disk space is getting low (18 GiB free, floor 24 GiB)."
                        ),
                        "{backend} {step:?} marked={marked}: {hint}"
                    );
                    assert!(
                        hint.contains("`reef ws release idle1` frees it"),
                        "{backend} {step:?} marked={marked}: {hint}"
                    );
                    assert!(
                        hint.ends_with(&alone.0),
                        "{backend} {step:?} marked={marked}: {hint}"
                    );
                }
            }
        }
    }

    /// #653: a missing install beside a sole store mismatch does not
    /// replace the move with the install's lead at `work`, nor add its
    /// sentence after the mismatch's hint at `describe`.
    #[test]
    fn a_missing_install_does_not_replace_a_store_mismatchs_move() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("package-lock.json"), "{}").unwrap();
        let missing = Some(reef_client::json::WorkspaceDisk {
            tracked_bytes: 0,
            build_bytes: 0,
            unshared_bytes: Some(0),
            files: 1,
            measured_at: None,
            incomplete: false,
            largest: Vec::new(),
            missing_dependencies: vec![".".into()],
        });
        for step in [Step::Work, Step::Describe] {
            let mut ws = stepped(step, State::Draft, false);
            ws.commit_id = "c0ffee".into();
            ws.path = temp.path().display().to_string();
            ws.attention =
                reef_client::json::AttentionMark::of(v1::Attention::StoreHashMismatch.into());
            ws.stores = vec![mounted("deps", "vendor/deps", false)];
            ws.disk = missing.clone();
            let (hint, next) = advise_with_disk(&ws, false, false, None);
            assert_eq!(
                next,
                ["reef", "ws", "move", "0123456789abcdef", "--change", "@"],
                "{step:?}: {hint}"
            );
            assert!(
                hint.starts_with("The lockfile no longer matches mounted store deps;"),
                "{step:?}: {hint}"
            );
            assert!(
                !hint.contains("package-lock.json") && !hint.contains("npm"),
                "{step:?}: {hint}"
            );
        }
    }

    /// #653 review: a `store-hash-mismatch` mark with every store verified
    /// is not a sole store mismatch, so a `low` disk does not hide
    /// `ws inspect`.
    #[test]
    fn a_verified_mark_keeps_ws_inspect_before_a_low_disk() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let inspect = ["reef", "ws", "inspect", "0123456789abcdef"];
        for step in [Step::Work, Step::Describe] {
            let mut ws = stepped(step, State::Draft, false);
            ws.commit_id = "c0ffee".into();
            ws.attention =
                reef_client::json::AttentionMark::of(v1::Attention::StoreHashMismatch.into());
            ws.stores = vec![mounted("deps", "vendor/deps", true)];
            let (hint, next) = advise_with_disk(&ws, false, false, Some(&low_disk(Some("idle1"))));
            assert_eq!(next, inspect, "{step:?}: {hint}");
            assert_eq!(
                hint, "It needs attention; inspect it before going on.",
                "{step:?}"
            );
        }
    }

    /// #653 review: at `resolve` and `ask` a sole store mismatch still
    /// yields to the conflict advice (#634), so a `low` disk keeps its own
    /// advice without the mismatch sentence, as main gives it.
    #[test]
    fn a_low_disk_leaves_resolve_and_ask_as_main_does() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let disk = low_disk(Some("idle1"));
        for step in [Step::Resolve, Step::Ask] {
            let mut ws = stepped(step, State::Draft, false);
            ws.commit_id = "c0ffee".into();
            ws.attention =
                reef_client::json::AttentionMark::of(v1::Attention::StoreHashMismatch.into());
            ws.stores = vec![mounted("deps", "vendor/deps", false)];
            let (hint, next) = advise_with_disk(&ws, false, false, Some(&disk));
            assert_eq!(next, ["reef", "ws", "release", "idle1"], "{step:?}: {hint}");
            assert!(
                hint.starts_with(
                    "The disk is nearly full (18 GiB free, floor 24 GiB): new workspaces are refused."
                ),
                "{step:?}: {hint}"
            );
            assert!(!hint.contains("no longer matches"), "{step:?}: {hint}");
            assert!(!hint.contains("space is freed"), "{step:?}: {hint}");
        }
    }

    /// #653 review: a `warn` disk's sentence and idle release prefix a sole
    /// store mismatch's move at `await_help`, at the `dependency` step and
    /// while behind trunk, through the early return before those arms.
    #[test]
    fn a_warn_disk_prefixes_a_store_mismatch_before_early_return_arms() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let warn = DiskStatus {
            level: "warn".into(),
            reasons: vec!["free_near_floor".into()],
            ..low_disk(Some("idle1"))
        };
        let cases: [(Step, State, Option<u32>); 3] = [
            (Step::AwaitHelp, State::Proposed, None),
            (Step::Dependency, State::Draft, None),
            (Step::Work, State::Draft, Some(4)),
        ];
        for (step, state, behind) in cases {
            let mut ws = stepped(step, state, false);
            ws.commit_id = "c0ffee".into();
            ws.behind_trunk = behind;
            ws.attention =
                reef_client::json::AttentionMark::of(v1::Attention::StoreHashMismatch.into());
            ws.stores = vec![mounted("deps", "vendor/deps", false)];
            let alone = advise_with_disk(&ws, false, false, None);
            assert_eq!(
                alone.1,
                ["reef", "ws", "move", "0123456789abcdef", "--change", "@"],
                "{step:?} behind={behind:?}: {}",
                alone.0
            );
            let (hint, next) = advise_with_disk(&ws, false, false, Some(&warn));
            assert_eq!(next, alone.1, "{step:?} behind={behind:?}: {hint}");
            assert_eq!(
                hint,
                format!(
                    "Free disk space is getting low (18 GiB free, floor 24 GiB). The largest idle workspace is idle1 (bot, 5.0 GiB); `reef ws release idle1` frees it. {}",
                    alone.0
                ),
                "{step:?} behind={behind:?}"
            );
        }
    }

    /// #646: every step other than `resolve` and `ask` gets the same move
    /// as `next` and named build for a store mismatch that is the only
    /// block.
    #[test]
    fn every_other_step_moves_and_names_the_build() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        for step in [
            Step::Work,
            Step::Describe,
            Step::Propose,
            Step::Land,
            Step::Wait,
            Step::Revise,
            Step::Publish,
            Step::Done,
            Step::AwaitHelp,
            Step::Dependency,
        ] {
            let mut ws = stepped(step, State::Draft, false);
            ws.commit_id = "c0ffee".into();
            ws.attention =
                reef_client::json::AttentionMark::of(v1::Attention::StoreHashMismatch.into());
            ws.stores = vec![mounted("deps", "vendor/deps", false)];
            let (hint, next) = advise_with_disk(&ws, false, false, None);
            assert_eq!(
                next,
                ["reef", "ws", "move", "0123456789abcdef", "--change", "@"],
                "{step:?}: {hint}"
            );
            assert!(!hint.contains("ws inspect"), "{step:?}: {hint}");
            assert!(
                hint.contains(
                    "`reef ws move 0123456789abcdef --change @` remounts it, and if its new lockfile has no build yet, the move names `reef store build deps --repo fedcba9876543210 --rev c0ffee`."
                ),
                "{step:?}: {hint}"
            );
        }
    }

    /// #646 review 2: on an overlay backend the move empties the upper
    /// layer, ignored files with it, so the move stays in the hint with the
    /// warning and `next` is the step's, as for a missing store (#602,
    /// ADR 0022).
    #[test]
    fn on_overlay_a_store_mismatch_names_the_move_and_leaves_next_to_the_step() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let store_hint = "The lockfiles no longer match mounted stores deps, web; `reef ws move 0123456789abcdef --change @` remounts them, and if a store has no build for its new lockfile yet, the move names `reef store build deps --repo fedcba9876543210 --rev c0ffee` for deps, then `reef store build web --repo fedcba9876543210 --rev c0ffee` for web.";
        let cases = [
            (
                Step::Work,
                "Work here; release it when done (a final snapshot is taken first).",
                ["reef", "ws", "release", "0123456789abcdef"]
                    .map(str::to_owned)
                    .to_vec(),
            ),
            (
                Step::Describe,
                "3 files changed, and the change has no description: describe it.",
                ["reef", "describe", "-m"].map(str::to_owned).to_vec(),
            ),
        ];
        for backend in ["overlayfs", "fuse-overlayfs"] {
            let overlay = format!(
                "On {backend}, the move also deletes ignored files (build output, .env): copy out what you need first."
            );
            for (step, step_hint, step_next) in &cases {
                let mut ws = stepped(*step, State::Draft, false);
                ws.commit_id = "c0ffee".into();
                ws.backend = backend.into();
                ws.attention =
                    reef_client::json::AttentionMark::of(v1::Attention::StoreHashMismatch.into());
                ws.stores = vec![
                    mounted("deps", "vendor/deps", false),
                    mounted("tools", "local/tools", true),
                    mounted("web", "other/web", false),
                ];
                let (hint, next) = advise_with_disk(&ws, false, false, None);
                assert_eq!(&next, step_next, "{backend} {step:?}: {hint}");
                assert_eq!(
                    hint,
                    format!("{step_hint} {store_hint} {overlay}"),
                    "{backend} {step:?}"
                );
                assert_eq!(
                    hint.matches("ignored files").count(),
                    1,
                    "{backend} {step:?}: {hint}"
                );
            }
        }
    }

    /// #646 review 2: on a non-overlay backend the move stays `next` and
    /// the hint carries no ignored-file warning.
    #[test]
    fn a_store_mismatch_moves_next_on_apfs_and_copy() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        for backend in ["apfs", "copy"] {
            let mut ws = stepped(Step::Work, State::Draft, false);
            ws.commit_id = "c0ffee".into();
            ws.backend = backend.into();
            ws.attention =
                reef_client::json::AttentionMark::of(v1::Attention::StoreHashMismatch.into());
            ws.stores = vec![mounted("deps", "vendor/deps", false)];
            let (hint, next) = advise_with_disk(&ws, false, false, None);
            assert_eq!(
                next,
                ["reef", "ws", "move", "0123456789abcdef", "--change", "@"],
                "{backend}: {hint}"
            );
            assert!(!hint.contains("ignored files"), "{backend}: {hint}");
        }
    }

    /// #646: advice that is not a store mismatch alone keeps main's answer:
    /// divergence, another blocking mark, a missing store or blocked mount,
    /// and a mark naming no unverified store keep `ws inspect` or their own
    /// advice.
    #[test]
    fn other_blocks_keep_main_advice_beside_a_store_mismatch() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let inspect = ["reef", "ws", "inspect", "0123456789abcdef"];
        let mut marked = stepped(Step::Work, State::Draft, false);
        marked.commit_id = "c0ffee".into();
        marked.attention =
            reef_client::json::AttentionMark::of(v1::Attention::StoreHashMismatch.into());
        marked.stores = vec![mounted("deps", "vendor/deps", false)];

        // A divergent change lists its commits.
        let mut divergent = marked.clone();
        divergent.divergent = true;
        divergent.change_id = "01".into();
        let (hint, next) = advise_with_disk(&divergent, false, false, None);
        assert!(hint.contains("reef abandon"), "{hint}");
        assert_eq!(next[..3], ["reef", "log", "--workspace"], "{hint}");

        // Any mark that blocks for another reason still sends to inspect.
        for mark in [
            v1::Attention::StaleRecovered,
            v1::Attention::FinalSnapshotFailed,
            v1::Attention::UpperMissing,
            v1::Attention::MountFailed,
        ] {
            let mut ws = marked.clone();
            ws.attention = reef_client::json::AttentionMark::of(mark.into());
            let (hint, next) = advise_with_disk(&ws, false, false, None);
            assert_eq!(
                hint, "It needs attention; inspect it before going on.",
                "{mark:?}"
            );
            assert_eq!(next, inspect, "{mark:?}");
        }

        // A `Detailed` mark with no details still blocks (old daemon).
        let mut missing_mark = marked.clone();
        missing_mark.attention =
            reef_client::json::AttentionMark::of(v1::Attention::StoreMissing.into());
        let (hint, next) = advise_with_disk(&missing_mark, false, false, None);
        assert_eq!(hint, "It needs attention; inspect it before going on.");
        assert_eq!(next, inspect);

        // A missing store beside the mismatch (a blocked mount or a store
        // left out) keeps main's advice.
        let mut beside_missing = marked.clone();
        beside_missing.missing_stores = vec![MissingStore {
            name: "tools".into(),
            lockfile_hash: "cd".into(),
            mount: "local/tools".into(),
            commit_id: "beef".into(),
            built: true,
        }];
        for step in [Step::Work, Step::Describe] {
            beside_missing.step = Some(
                match step {
                    Step::Work => "work",
                    _ => "describe",
                }
                .into(),
            );
            let (hint, next) = advise_with_disk(&beside_missing, false, false, None);
            assert_eq!(hint, "It needs attention; inspect it before going on.");
            assert_eq!(next, inspect);
        }

        // A mark naming no unverified store has no build to name.
        let mut no_store = marked.clone();
        no_store.stores = vec![mounted("deps", "vendor/deps", true)];
        let (hint, next) = advise_with_disk(&no_store, false, false, None);
        assert_eq!(hint, "It needs attention; inspect it before going on.");
        assert_eq!(next, inspect);

        // A lease in its grace outside `ws run` renews first, then gives
        // the move (#652).
        let mut in_grace = marked.clone();
        in_grace.lease.as_mut().unwrap().state = "in_grace".into();
        let (hint, next) = advise_with_disk(&in_grace, false, false, None);
        assert_eq!(next, ["reef", "ws", "renew", "0123456789abcdef"]);
        assert_eq!(
            hint,
            "Its lease ran out; renew it to keep working here, or release it. It is reclaimed when the grace period ends. The lockfile no longer matches mounted store deps; `reef here` gives the move that remounts it once the lease is renewed."
        );
        // Inside `ws run` the lease's grace is no block, so the store
        // advice leads there.
        let (hint, next) = advise_with_disk(&in_grace, true, false, None);
        assert_eq!(
            next,
            ["reef", "ws", "move", "0123456789abcdef", "--change", "@"],
            "{hint}"
        );
        assert!(
            hint.starts_with("The lockfile no longer matches mounted store deps;"),
            "{hint}"
        );
    }

    /// #652: a workspace in its lease grace outside `ws run` whose only
    /// block is a store mismatch renews first, naming each mismatched store
    /// in the hint. Inside `ws run` the grace is no block and #646's move
    /// advice leads, and on an overlay backend the grace still leads.
    #[test]
    fn a_store_mismatch_in_grace_renews_first() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let grace = "Its lease ran out; renew it to keep working here, or release it. It is reclaimed when the grace period ends.";
        let renew = ["reef", "ws", "renew", "0123456789abcdef"];
        let move_next = ["reef", "ws", "move", "0123456789abcdef", "--change", "@"];

        let mut one = stepped(Step::Work, State::Draft, false);
        one.commit_id = "c0ffee".into();
        one.attention =
            reef_client::json::AttentionMark::of(v1::Attention::StoreHashMismatch.into());
        one.stores = vec![mounted("deps", "vendor/deps", false)];
        one.lease.as_mut().unwrap().state = "in_grace".into();
        let (hint, next) = advise_with_disk(&one, false, false, None);
        assert_eq!(next, renew, "{hint}");
        assert_eq!(
            hint,
            format!(
                "{grace} The lockfile no longer matches mounted store deps; `reef here` gives the move that remounts it once the lease is renewed."
            )
        );

        let mut two = stepped(Step::Describe, State::Draft, false);
        two.commit_id = "c0ffee".into();
        two.stores = vec![
            mounted("deps", "vendor/deps", false),
            mounted("tools", "local/tools", true),
            mounted("web", "other/web", false),
        ];
        two.lease.as_mut().unwrap().state = "in_grace".into();
        let (hint, next) = advise_with_disk(&two, false, false, None);
        assert_eq!(next, renew, "{hint}");
        assert_eq!(
            hint,
            format!(
                "{grace} The lockfiles no longer match mounted stores deps, web; `reef here` gives the move that remounts them once the lease is renewed."
            )
        );
        assert!(!hint.contains("tools"), "{hint}");

        // Inside `ws run` the grace is no block: #646's move advice leads.
        let (hint, next) = advise_with_disk(&two, true, false, None);
        assert_eq!(next, move_next, "{hint}");
        assert!(
            hint.starts_with(
                "The lockfiles no longer match mounted stores deps, web; `reef ws move 0123456789abcdef --change @` remounts them, and if a store has no build for its new lockfile yet, the move names `reef store build deps --repo fedcba9876543210 --rev c0ffee` for deps, then `reef store build web --repo fedcba9876543210 --rev c0ffee` for web."
            ),
            "{hint}"
        );

        // On an overlay backend the grace still leads; the move replaces
        // it once the lease is renewed (#646).
        for backend in ["overlayfs", "fuse-overlayfs"] {
            let mut ws = one.clone();
            ws.backend = backend.into();
            let (hint, next) = advise_with_disk(&ws, false, false, None);
            assert_eq!(next, renew, "{backend}: {hint}");
            assert_eq!(
                hint,
                format!(
                    "{grace} The lockfile no longer matches mounted store deps; `reef here` gives the move that remounts it once the lease is renewed."
                ),
                "{backend}"
            );
            let mut renewed = ws.clone();
            renewed.lease.as_mut().unwrap().state = "active".into();
            let (hint, next) = advise_with_disk(&renewed, false, false, None);
            assert_eq!(
                next,
                ["reef", "ws", "release", "0123456789abcdef"],
                "{backend}: {hint}"
            );
            assert!(
                hint.contains("also deletes ignored files"),
                "{backend}: {hint}"
            );
        }
    }

    /// #652: in grace, a mark naming no unverified store and a missing
    /// store beside the mismatch keep `ws inspect`, and `resolve`/`ask`
    /// keep their conflict path's advice.
    #[test]
    fn a_store_mismatch_in_grace_keeps_other_advice() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let inspect = ["reef", "ws", "inspect", "0123456789abcdef"];
        let grace = "Its lease ran out; renew it to keep working here, or release it. It is reclaimed when the grace period ends.";

        let mut no_store = stepped(Step::Work, State::Draft, false);
        no_store.commit_id = "c0ffee".into();
        no_store.attention =
            reef_client::json::AttentionMark::of(v1::Attention::StoreHashMismatch.into());
        no_store.stores = vec![mounted("deps", "vendor/deps", true)];
        no_store.lease.as_mut().unwrap().state = "in_grace".into();
        let (hint, next) = advise_with_disk(&no_store, false, false, None);
        assert_eq!(hint, "It needs attention; inspect it before going on.");
        assert_eq!(next, inspect);

        let mut beside_missing = stepped(Step::Work, State::Draft, false);
        beside_missing.commit_id = "c0ffee".into();
        beside_missing.attention =
            reef_client::json::AttentionMark::of(v1::Attention::StoreHashMismatch.into());
        beside_missing.stores = vec![mounted("deps", "vendor/deps", false)];
        beside_missing.missing_stores = vec![MissingStore {
            name: "tools".into(),
            lockfile_hash: "cd".into(),
            mount: "local/tools".into(),
            commit_id: "beef".into(),
            built: true,
        }];
        beside_missing.lease.as_mut().unwrap().state = "in_grace".into();
        let (hint, next) = advise_with_disk(&beside_missing, false, false, None);
        assert_eq!(hint, "It needs attention; inspect it before going on.");
        assert_eq!(next, inspect);

        for step in [Step::Resolve, Step::Ask] {
            let mut ws = stepped(step, State::Draft, false);
            ws.commit_id = "c0ffee".into();
            ws.attention =
                reef_client::json::AttentionMark::of(v1::Attention::StoreHashMismatch.into());
            ws.stores = vec![mounted("deps", "vendor/deps", false)];
            ws.lease.as_mut().unwrap().state = "in_grace".into();
            let (hint, next) = advise_with_disk(&ws, false, false, None);
            assert_eq!(
                next,
                ["reef", "ws", "renew", "0123456789abcdef"],
                "{step:?}"
            );
            assert_eq!(hint, grace, "{step:?}");
        }
    }

    /// #608 review: a daemon older than API revision 78 names no missing
    /// store, so a store-missing workspace is sent to `ws inspect`, as
    /// before #602.
    #[test]
    fn a_store_missing_mark_naming_no_store_blocks() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        for step in [Step::Work, Step::Describe] {
            let mut ws = stepped(step, State::Draft, false);
            ws.attention = reef_client::json::AttentionMark::of(v1::Attention::StoreMissing.into());
            let (hint, next) = advise_with_disk(&ws, false, false, None);
            assert_eq!(
                next,
                ["reef", "ws", "inspect", "0123456789abcdef"],
                "{step:?}: {hint}"
            );
        }
    }

    /// #608 review: on an overlay backend a move empties the workspace's
    /// upper layer, ignored files with it, so the move that mounts a
    /// built store is a sentence that says so, never `next`.
    #[test]
    fn on_overlay_the_mount_is_not_next() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let temp = tempfile::tempdir().unwrap();
        for backend in ["overlayfs", "fuse-overlayfs"] {
            let mut ws = stepped(Step::Work, State::Draft, false);
            ws.path = temp.path().display().to_string();
            ws.backend = backend.into();
            let alone = advise_with_disk(&ws, false, false, None);
            ws.attention = reef_client::json::AttentionMark::of(v1::Attention::StoreMissing.into());
            ws.missing_stores = vec![MissingStore {
                name: "deps".into(),
                lockfile_hash: "ab".into(),
                mount: "vendor/deps".into(),
                commit_id: "c0ffee".into(),
                built: true,
            }];
            let (hint, next) = advise_with_disk(&ws, false, false, None);
            assert_eq!(next, alone.1, "{backend}: {hint}");
            assert!(
                hint.contains(
                    "`reef ws move 0123456789abcdef --change @` mounts it at vendor/deps"
                ),
                "{backend}: {hint}"
            );
            assert!(hint.contains("ignored files"), "{backend}: {hint}");
        }
    }

    #[test]
    fn missing_dependencies_name_the_install() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("web")).unwrap();
        std::fs::write(temp.path().join("web/package-lock.json"), "{}").unwrap();
        let mut ws = workspace("active", Some("active"));
        ws.path = temp.path().display().to_string();
        ws.disk = Some(reef_client::json::WorkspaceDisk {
            tracked_bytes: 0,
            build_bytes: 0,
            unshared_bytes: Some(0),
            files: 1,
            measured_at: None,
            incomplete: false,
            largest: Vec::new(),
            missing_dependencies: vec!["web".into()],
        });
        let (hint, next) = advise_with_disk(&ws, false, false, None);
        assert!(
            hint.starts_with("web has package-lock.json but no node_modules"),
            "{hint}"
        );
        let web = temp.path().join("web").display().to_string();
        assert_eq!(next, ["npm", "ci", "--prefix", web.as_str()]);
    }

    // #333: a docs-only change learned to install packages, never to
    // describe itself.
    #[test]
    fn a_missing_install_is_beside_the_step_once_there_is_work() {
        use v1::{ChangeStep as Step, LifecycleState as State};
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("uv.lock"), "").unwrap();
        let missing = Some(reef_client::json::WorkspaceDisk {
            tracked_bytes: 0,
            build_bytes: 0,
            unshared_bytes: Some(0),
            files: 1,
            measured_at: None,
            incomplete: false,
            largest: Vec::new(),
            missing_dependencies: vec![".".into()],
        });
        for (step, state, beside) in [
            (Step::Describe, State::Draft, true),
            (Step::Propose, State::Draft, true),
            (Step::Revise, State::Declined, true),
            (Step::Land, State::Proposed, false),
            (Step::Wait, State::Proposed, false),
            (Step::Publish, State::Draft, false),
            (Step::Done, State::Landed, false),
        ] {
            let mut ws = stepped(step, state, false);
            let alone = advise_with_disk(&ws, false, false, None);
            ws.path = temp.path().display().to_string();
            ws.disk.clone_from(&missing);
            let (hint, next) = advise_with_disk(&ws, false, false, None);
            assert_eq!(next, alone.1, "{step:?}: {hint}");
            if beside {
                assert_eq!(
                    hint,
                    format!(
                        "{} This workspace has uv.lock but no .venv; to build here, run `uv sync --frozen --directory {}/.`.",
                        alone.0, ws.path
                    ),
                    "{step:?}"
                );
            } else {
                assert_eq!(hint, alone.0, "{step:?}");
            }
        }
        // A newer daemon's step, which this CLI does not know.
        let mut ws = stepped(Step::Work, State::Draft, false);
        ws.step = Some("unknown".into());
        ws.path = temp.path().display().to_string();
        ws.disk = missing;
        assert_eq!(advise_with_disk(&ws, false, false, None).1[0], "uv");
    }

    /// R3.29 test 18: the resolve hint carries the what-or-how test.
    #[test]
    fn the_resolve_hint_names_the_escalation() {
        let ws = stepped(v1::ChangeStep::Resolve, v1::LifecycleState::Draft, false);
        let (hint, next) = advise(&ws, false, false);
        assert!(hint.contains("reef ask --reason intent"), "{hint}");
        assert!(hint.contains("different behavior"), "{hint}");
        assert!(hint.contains("a snapshot records the result"), "{hint}");
        assert_eq!(next, ["reef", "conflict", "show", "--hunks"]);
    }

    /// R3.29 test 18: an escalation waits, and never suggests asking again.
    #[test]
    fn an_escalation_waits_and_never_asks_again() {
        let mut ws = stepped(v1::ChangeStep::Ask, v1::LifecycleState::Draft, false);
        ws.conflict_block_reason = Some("intent".to_owned());
        ws.help_request_id = Some("cmt_0123456789abcdef".to_owned());
        let (hint, next) = advise(&ws, false, false);
        assert!(hint.contains("asked what to build"), "{hint}");
        assert!(hint.contains("cmt_0123456789abcdef"), "{hint}");
        assert!(!hint.contains("reef ask"), "{hint}");
        assert_eq!(next[..4], ["reef", "op", "watch", "--kind"]);
        assert_eq!(next[4], "conflict-assignment");
    }
}
