//! `MaintenanceService.MigrateRepository`'s check (R4.03 PR 9e-2, ADR 0128
//! decision 14): whether a git-backed repository can move to Reef's own
//! format. It runs the converter ([`reef_lib::jj::migrate`]) into its staging
//! directory, which it then removes, and lists what would stop a migration.
//! It changes nothing else: it imports no git ref and writes no operation.
//!
//! A run holds the daemon's maintenance lock, so no GC or backup runs beside
//! it; a lock on the repository's `.jj`, which keeps out every other run,
//! another daemon's too; and jj's working-copy lock of each of the user's
//! workspaces, so the converter reads one state of them. It blocks its thread
//! throughout: call it from a blocking context.

use std::collections::HashSet;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use reef_api::v1;
use reef_lib::error::{Classify, ErrorChain, ErrorKind};
use reef_lib::jj::UserSettings;
use reef_lib::jj::lifecycle::LifecycleState;
use reef_lib::jj::migrate::{
    self, CommitShape, MigrateError, MigrateOptions, Migrated, Progress, Survey,
};
use reef_store_core::objects::over_commit_limits;

use crate::backend::probe::filesystem_name;
use crate::daemon::AppState;
use crate::db::{Db, DbError};
use crate::disk::{bytes, volume};
use crate::error::{Advice, Advise};
use crate::model::{RepoId, RepositoryRecord, WorkspaceState};

/// The most entries each list of [`v1::MigrationLosses`] holds.
const LIST_CAP: usize = 100;

/// The most refs a blocker's message names, and commits a warning names.
const NAMED: usize = 5;

/// Where to get `jj`, for the one step that needs it.
const JJ_INSTALL: &str = "https://docs.jj-vcs.dev/latest/install-and-setup/";

/// The names macOS gives the network filesystems, and Linux's magic numbers
/// for NFS, SMB, CIFS, and SMB2, as [`filesystem_name`] spells them.
const NETWORK_FILESYSTEMS: [&str; 8] = [
    "nfs",
    "smbfs",
    "afpfs",
    "webdav",
    "0x6969",
    "0x517b",
    "0xff534d42",
    "0xfe534d42",
];

/// Why a check could not be carried out. What stands in the way of a
/// migration is no error: the report lists it.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MigrateCheckError {
    /// The daemon's shutdown stopped the check, which removed what it made.
    #[error("the daemon is stopping, so the check did not finish: run it again")]
    Stopping,
    /// The database failed.
    #[error(transparent)]
    Db(#[from] DbError),
    /// The converter failed, or another run holds the repository.
    #[error(transparent)]
    Migrate(#[from] MigrateError),
    /// A file of the repository or its volume could not be read.
    #[error("cannot read {}", path.display())]
    Io {
        /// The path.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
}

impl Classify for MigrateCheckError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Stopping => ErrorKind::Unavailable,
            Self::Db(error) => error.kind(),
            Self::Migrate(error) => error.kind(),
            Self::Io { source, .. } => reef_lib::error::classify_by_source(source),
        }
    }
}

impl Advise for MigrateCheckError {
    fn advice(&self) -> Option<Advice> {
        match self {
            Self::Db(error) => error.advice(),
            _ => None,
        }
    }
}

/// Checks whether `record`'s repository can migrate. `cancel` stops it at
/// the converter's next check, and `progress` is told how far it has got.
pub fn check(
    state: &AppState,
    record: &RepositoryRecord,
    settings: &UserSettings,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<v1::MigrationCheck, MigrateCheckError> {
    let root = record.root.as_path();
    let _repo = migrate::lock(root)?;
    let mut report = v1::MigrationCheck {
        repo_id: record.id.as_hex(),
        ..Default::default()
    };
    report.blockers = daemon_blockers(&state.db, record.id)?;
    pollster::block_on(inspect(
        state,
        record,
        settings,
        cancel,
        progress,
        &mut report,
    ))
    .or_else(|error| refused(error, &mut report))?;
    report.ready = report.blockers.is_empty();
    Ok(report)
}

/// Lists a refusal of the converter as a blocker, and a volume that ran out of
/// room wherever the check wrote; anything else is why the check failed.
fn refused(
    error: MigrateCheckError,
    report: &mut v1::MigrationCheck,
) -> Result<(), MigrateCheckError> {
    let MigrateCheckError::Migrate(error) = error else {
        return Err(error);
    };
    // A volume may report room that it does not have.
    if out_of_space(&error) {
        report.blockers.push(blocker(
            "LOW_DISK_SPACE",
            format!(
                "the repository's volume ran out of room during the check ({}): make room, \
                 a migration may take up to {}",
                ErrorChain(&error),
                bytes(report.recommended_bytes)
            ),
            None,
        ));
        return Ok(());
    }
    let Some(refusal) = error.refusal() else {
        return Err(error.into());
    };
    report.blockers.push(blocker(
        refusal.reason,
        ErrorChain(&error).to_string(),
        refusal.next,
    ));
    Ok(())
}

/// The part of the check that reads the repository.
async fn inspect(
    state: &AppState,
    record: &RepositoryRecord,
    settings: &UserSettings,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
    report: &mut v1::MigrationCheck,
) -> Result<(), MigrateCheckError> {
    let root = record.root.as_path();
    // First: what a killed run left may be what fills the disk.
    migrate::discard(root)?;
    if let Some(found) = misplaced(root)? {
        report.blockers.push(found);
        return Ok(());
    }
    let estimate = migrate::estimate(root)?;
    let repo_path = root.join(".jj/repo");
    let space = volume::space(&repo_path).map_err(|source| MigrateCheckError::Io {
        path: repo_path,
        source,
    })?;
    let floor = state
        .config
        .file
        .disk
        .floor
        .resolve(space.total, volume::auto_floor);
    let (typical, upper) = (estimate.typical_free(floor), estimate.upper_free(floor));
    report.free_bytes = estimate.free;
    report.required_bytes = typical.min(upper);
    report.recommended_bytes = typical.max(upper);
    let mut short = estimate.free < report.required_bytes;
    // A full volume has no room for jj's lock files, and a run that converts nothing
    // needs no locks.
    let mut _checkouts = None;
    if !short {
        match migrate::hold(root).await {
            Ok(held) => _checkouts = Some(held),
            // APFS reports room when not one more file can be made.
            Err(error) if out_of_space(&error) => short = true,
            Err(error) => return Err(error.into()),
        }
    }
    let survey = migrate::survey(root).await?;
    report_survey(&survey, root, report);
    report
        .blockers
        .extend(unknown_workspaces(state, root, &survey.reef_workspaces)?);

    if short {
        report.blockers.push(blocker(
            "LOW_DISK_SPACE",
            if estimate.free < report.required_bytes {
                format!(
                    "{} are free on the repository's volume, under the {} a migration needs, \
                     the disk floor of {} included: make room",
                    bytes(estimate.free),
                    bytes(report.required_bytes),
                    bytes(floor)
                )
            } else {
                format!(
                    "no file can be made on the repository's volume, which says {} are free: \
                     make room",
                    bytes(estimate.free)
                )
            },
            None,
        ));
        return Ok(());
    }
    if estimate.free < report.recommended_bytes {
        report.warnings.push(format!(
            "{} are free on the repository's volume: a migration may take up to {}, the disk \
             floor included",
            bytes(estimate.free),
            bytes(report.recommended_bytes)
        ));
    }

    let _staging = Staging(root);
    let options = MigrateOptions {
        min_free_bytes: floor,
        cancel,
    };
    let migrated = migrate::migrate(root, settings, options, progress).await?;
    report_worktree_heads(&survey, &migrated, root, report);
    // What jj has not imported, or git cannot read, was not checked.
    report.fully_checked = report.unimported_git_refs.is_empty() && survey.unreadable.is_empty();
    report
        .warnings
        .extend(over_store_limits(&migrated.merges_and_conflicts));
    let left_in_git = survey.left_in_git(&migrated);
    report.losses = Some(losses(migrated, left_in_git));
    Ok(())
}

/// The warning that names the commits no store takes, if there are any.
fn over_store_limits(commits: &[CommitShape]) -> Option<String> {
    let over: Vec<String> = commits
        .iter()
        .filter_map(|commit| {
            let over = over_commit_limits(commit.parents, commit.trees)?;
            Some(format!(
                "{} has {} {} (at most {})",
                commit.id, over.count, over.what, over.most
            ))
        })
        .collect();
    let (commits, are, subject, object) = match over.len() {
        0 => return None,
        1 => ("commit", "is", "it", "it"),
        _ => ("commits", "are", "they", "them"),
    };
    Some(format!(
        "{} {commits} {are} too wide for a Reef store server, which is optional: {}. The \
         migration is not stopped and nothing is wrong with the {commits}, but {subject}, and any \
         commit built on {object}, cannot be pushed to a store server",
        over.len(),
        listed(&over)
    ))
}

/// Whether `error` comes of a volume with no room, as the system or SQLite says it.
fn out_of_space(error: &MigrateError) -> bool {
    let first: &dyn std::error::Error = error;
    std::iter::successors(Some(first), |error| error.source()).any(|error| {
        let system = error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::StorageFull);
        let sqlite = error
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code);
        // gix keeps the system's error only in its message; 28 is `ENOSPC`.
        system
            || sqlite == Some(rusqlite::ErrorCode::DiskFull)
            || error.to_string().contains("(os error 28)")
    })
}

/// Removes the staging directory when a check ends, however it ends: a run
/// that succeeds leaves it, for a swap.
struct Staging<'a>(&'a Path);

impl Drop for Staging<'_> {
    fn drop(&mut self) {
        if let Err(error) = migrate::discard(self.0) {
            tracing::warn!(
                error = %ErrorChain(&error),
                "the migration check's staging directory is left; the next run removes it"
            );
        }
    }
}

fn blocker(reason: &str, message: String, next: Option<String>) -> v1::MigrationBlocker {
    v1::MigrationBlocker {
        reason: reason.to_owned(),
        message,
        next: next.unwrap_or_default(),
    }
}

/// The live work the daemon's database holds on the repository.
fn daemon_blockers(db: &Db, repo: RepoId) -> Result<Vec<v1::MigrationBlocker>, DbError> {
    let mut blockers = Vec::new();
    let live = [WorkspaceState::Active, WorkspaceState::Releasing];
    for workspace in db.workspaces(Some(repo), &live)? {
        blockers.push(blocker(
            "WORKSPACES_ACTIVE",
            format!(
                "workspace {} of {} is {} at {}: release it",
                workspace.id,
                workspace.owner,
                workspace.state.as_str(),
                workspace.path.display()
            ),
            Some(format!("reef ws release {}", workspace.id)),
        ));
    }
    let mut queued = Vec::new();
    for landing in db.open_landings(repo)? {
        for change in &landing.changes {
            // A change withdrawn while its batch waits to fill leaves the row
            // queued until the queue gets to it, with nothing left to land.
            let lifecycle = db.lifecycle_row(repo, &change.change_id)?;
            if lifecycle.is_some_and(|row| row.state != LifecycleState::Queued.as_str()) {
                continue;
            }
            queued.push((
                format!("landing {}", landing.row.id),
                change.change_id.clone(),
            ));
        }
    }
    for row in db.queued_without_landing(repo)? {
        queued.push(("a queued change".to_owned(), row.change_id));
    }
    for (what, change) in queued {
        blockers.push(blocker(
            "MIGRATION_BUSY",
            format!(
                "{what} has change {change} in the landing queue: let it land, or withdraw the \
                 proposal"
            ),
            Some(format!("reef proposal withdraw {change} --repo {repo}")),
        ));
    }
    for job in db.open_jobs()? {
        if job.repo_id == repo {
            blockers.push(blocker(
                "MIGRATION_BUSY",
                format!(
                    "job {} is queued or running: let it finish, or cancel it",
                    job.id
                ),
                Some(format!("reef job cancel {} --repo {repo}", job.id)),
            ));
        }
    }
    Ok(blockers)
}

/// A `.jj` on a network volume, where the converter's locks and syncs cannot
/// be trusted, or a `.jj/repo` on another volume, which the swap could not
/// rename within `.jj`.
fn misplaced(root: &Path) -> Result<Option<v1::MigrationBlocker>, MigrateCheckError> {
    let jj = root.join(".jj");
    let repo = jj.join("repo");
    let read = |path: &Path| {
        let path = path.to_owned();
        move |source| MigrateCheckError::Io { path, source }
    };
    let filesystem = filesystem_name(&jj).map_err(read(&jj))?;
    if NETWORK_FILESYSTEMS.contains(&filesystem.as_str()) {
        return Ok(Some(blocker(
            "NETWORK_VOLUME",
            format!(
                "{} is on a network volume ({filesystem}): move the repository to a local disk",
                jj.display()
            ),
            None,
        )));
    }
    let device = |path: &Path| {
        std::fs::metadata(path)
            .map(|found| found.dev())
            .map_err(read(path))
    };
    if device(&jj)? != device(&repo)? {
        return Ok(Some(blocker(
            "OTHER_VOLUME",
            format!(
                "{} is on another volume than {}: move it back onto the same one",
                repo.display(),
                jj.display()
            ),
            None,
        )));
    }
    Ok(None)
}

/// Lists what the source holds that stops a migration or is worth knowing.
fn report_survey(survey: &Survey, root: &Path, report: &mut v1::MigrationCheck) {
    if !survey.git_remotes.is_empty() {
        report.blockers.push(blocker(
            "GIT_REMOTES",
            format!(
                "the repository has a git remote ({}), and a migrated repository cannot publish \
                 to it or fetch from it until R4.14 to R4.16: a migration will need `--force`",
                survey.git_remotes.join(", ")
            ),
            None,
        ));
    }
    let refs = &survey.unimported_refs;
    if !refs.is_empty() {
        let named = listed(refs);
        report.blockers.push(not_imported(
            format!(
                "jj has not imported {named}, so what only git holds there was not checked: \
                 registering the repository again imports it"
            ),
            Some(register(root)),
        ));
        report.unimported_git_refs.clone_from(refs);
    }
    // Not for `reef repo register`: `jj` takes a ref it cannot read for deleted.
    for missing in [true, false] {
        let found: Vec<_> = survey
            .unreadable
            .iter()
            .filter(|held| held.missing == missing)
            .map(|held| match &held.id {
                Some(id) => format!("{} ({id:.12})", held.name),
                None => held.name.clone(),
            })
            .collect();
        if found.is_empty() {
            continue;
        }
        let (reason, why) = if missing {
            ("MIGRATION_SOURCE_INCOMPLETE", "is not in the repository")
        } else {
            ("MIGRATION_SOURCE_CORRUPT", "does not read back")
        };
        let fsck = survey.fsck();
        report.blockers.push(blocker(
            reason,
            format!(
                "git cannot read what {} names, which {why}: what it reaches was not checked. \
                 Restore it, as `{fsck}` names it, or delete the ref",
                listed(&found)
            ),
            Some(fsck),
        ));
    }
    for (name, path) in &survey.unimported_heads {
        report
            .unimported_git_refs
            .push(format!("HEAD in jj workspace {name}"));
        report.blockers.push(not_imported(
            format!(
                "jj has not imported the HEAD of jj workspace `{name}` at {}: run `{} git \
                 import`. Only `jj` takes in another workspace's HEAD; if you have none, install \
                 it from {JJ_INSTALL}",
                path.display(),
                migrate::jj_command(path)
            ),
            None,
        ));
    }
}

/// The command that imports what git has into the repository at `root`.
fn register(root: &Path) -> String {
    format!(
        "reef repo register {}",
        migrate::quoted(&root.to_string_lossy())
    )
}

/// The first [`NAMED`] of `names`, and how many more there are.
fn listed(names: &[String]) -> String {
    let shown = names[..names.len().min(NAMED)].join(", ");
    match names.len().checked_sub(NAMED) {
        Some(more) if more > 0 => format!("{shown} and {more} more"),
        _ => shown,
    }
}

/// Lists the git worktrees whose detached `HEAD` the run did not convert.
fn report_worktree_heads(
    survey: &Survey,
    migrated: &Migrated,
    root: &Path,
    report: &mut v1::MigrationCheck,
) {
    for head in survey.unheld_heads(migrated) {
        let at = head.worktree.display();
        report
            .unimported_git_refs
            .push(format!("HEAD of git worktree {at}"));
        report.blockers.push(not_imported(
            format!(
                "the git worktree at {at} has a detached HEAD, {:.12}, which jj does not import \
                 and no branch it has reaches: make a branch of it",
                head.commit.to_string()
            ),
            // The branch is then one to import.
            Some(format!("{} && {}", head.keep, register(root))),
        ));
    }
}

fn not_imported(message: String, next: Option<String>) -> v1::MigrationBlocker {
    blocker("GIT_REFS_NOT_IMPORTED", message, next)
}

/// Workspaces in the view named as Reef's own that this daemon never made: a
/// migration would leave them out, and they may be another daemon's.
fn unknown_workspaces(
    state: &AppState,
    root: &Path,
    named: &[String],
) -> Result<Option<v1::MigrationBlocker>, DbError> {
    let known: HashSet<String> = state
        .db
        .workspaces(None, &[])?
        .iter()
        .map(|workspace| workspace.id.jj_workspace_name())
        .collect();
    let unknown: Vec<&str> = named
        .iter()
        .filter(|name| !known.contains(*name))
        .map(String::as_str)
        .collect();
    Ok((!unknown.is_empty()).then(|| {
        blocker(
            "UNKNOWN_REEF_WORKSPACE",
            format!(
                "jj's view names Reef workspaces this daemon does not know ({}), which another \
                 daemon may hold: release them there, or run `{} workspace forget -- {}`. If you \
                 have no `jj`, install it from {JJ_INSTALL}",
                unknown.join(", "),
                migrate::jj_command(root),
                unknown.join(" ")
            ),
            None,
        )
    }))
}

fn count(length: usize) -> u64 {
    u64::try_from(length).unwrap_or(u64::MAX)
}

fn capped<T>(mut list: Vec<T>) -> Vec<T> {
    list.truncate(LIST_CAP);
    list
}

fn losses(migrated: Migrated, left_in_git: Vec<String>) -> v1::MigrationLosses {
    v1::MigrationLosses {
        git_only_ref_count: count(left_in_git.len()),
        git_only_refs: capped(left_in_git),
        conflicted_commits: count(migrated.conflicted_commits),
        unresolved_commit_count: count(migrated.unresolved_commits.len()),
        unresolved_commits: capped(migrated.unresolved_commits)
            .iter()
            .map(ToString::to_string)
            .collect(),
        unresolved_tree_count: count(migrated.unresolved_trees.len()),
        unresolved_trees: capped(migrated.unresolved_trees),
        annotated_tag_count: count(migrated.annotated_tags.len()),
        annotated_tags: capped(migrated.annotated_tags),
        note_ref_count: count(migrated.note_refs.len()),
        note_refs: capped(migrated.note_refs),
        lfs_pointers: migrated.lfs_pointers,
        not_carried: capped(migrated.not_carried),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::LandingChangeRow;
    use crate::db::jobs::insert_job_in;
    use crate::db::jobs::tests::job;
    use crate::landing::{Requester, new_row};
    use crate::model::Timestamp;

    #[test]
    fn a_local_filesystem_is_not_a_network_one() {
        let dir = tempfile::tempdir().unwrap();
        let name = filesystem_name(dir.path()).unwrap();
        assert!(!NETWORK_FILESYSTEMS.contains(&name.as_str()), "{name}");
        assert_eq!(misplaced_name(dir.path()), None);
    }

    #[test]
    fn a_full_volume_is_known_where_only_the_message_says_so() {
        // As gix reports a scratch repository it cannot write.
        let full = MigrateError::Git("could not write: full (os error 28)".into());
        assert!(out_of_space(&full));
        assert!(!out_of_space(&MigrateError::Git("a corrupt object".into())));
    }

    #[test]
    fn a_queued_landing_and_an_open_job_are_named_with_their_next_steps() {
        let db = Db::open_in_memory().unwrap();
        let record = RepositoryRecord {
            id: "aaaa000000000001".parse().unwrap(),
            root: "/src/app".into(),
            jj_repo_path: "/src/app/.jj/repo".into(),
            colocated: true,
            registered_at: Timestamp(1),
            tracked_files: None,
        };
        db.insert_repository(&record).unwrap();
        let repo = record.id;
        let landing = new_row(repo, "main", &Requester::default());
        let change = LandingChangeRow {
            change_id: "kkkk".to_owned(),
            queued_commit: "c".repeat(40),
            ..LandingChangeRow::default()
        };
        db.write_landings(&[(landing.clone(), vec![change])], None)
            .unwrap();
        db.in_transaction(|tx| insert_job_in(tx, &job(repo, "job_1", 1)))
            .unwrap();

        let found = daemon_blockers(&db, repo).unwrap();

        let found: Vec<_> = found
            .iter()
            .map(|blocker| (blocker.reason.as_str(), blocker.next.clone()))
            .collect();
        assert_eq!(
            found,
            [
                (
                    "MIGRATION_BUSY",
                    format!("reef proposal withdraw kkkk --repo {repo}")
                ),
                (
                    "MIGRATION_BUSY",
                    format!("reef job cancel job_1 --repo {repo}")
                ),
            ]
        );
    }

    #[test]
    fn many_commits_over_a_limit_are_counted_and_the_first_named() {
        let merge = |n: usize, parents: usize| CommitShape {
            id: format!("{n:040x}").parse().unwrap(),
            parents,
            trees: 1,
        };
        let fits = [merge(0, 2)];
        assert_eq!(over_store_limits(&fits), None);

        let one = over_store_limits(&[merge(1, 2000)]).unwrap();
        assert!(one.starts_with("1 commit is too wide"), "{one}");
        assert!(
            one.contains("with the commit, but it, and any commit built on it, cannot"),
            "{one}"
        );

        let many: Vec<_> = (1..=NAMED + 2).map(|n| merge(n, 2000)).collect();
        let warning = over_store_limits(&many).unwrap();

        assert!(warning.starts_with("7 commits are too wide"), "{warning}");
        assert!(warning.contains("and 2 more. The migration"), "{warning}");
        assert!(
            warning.contains(&many[NAMED - 1].id.to_string()),
            "{warning}"
        );
        assert!(!warning.contains(&many[NAMED].id.to_string()), "{warning}");
    }

    fn misplaced_name(dir: &Path) -> Option<String> {
        std::fs::create_dir_all(dir.join(".jj/repo")).unwrap();
        misplaced(dir).unwrap().map(|found| found.reason)
    }
}
