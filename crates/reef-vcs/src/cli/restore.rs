//! `reef restore` (R1.18, ADR 0020): the daemon's state from a backup.
//! Restore is offline: it never talks to the daemon, and refuses to run
//! while one holds the state directory. The daemon's binary restores
//! (`reef-daemon restore`, R2.05); this prints what it reported.

use std::ffi::OsString;
use std::path::PathBuf;

use reef_client::build::shell_quote;
use reef_client::json::Restored;

use super::out::Out;
use super::{CliError, Global, absolute, helper};

/// `reef restore`.
#[derive(Debug, clap::Args)]
#[command(
    after_help = "Stop the daemon first: reef daemon stop && reef restore <dir> --force && reef daemon start"
)]
pub(crate) struct Args {
    /// The backup directory to restore from.
    dir: PathBuf,
    /// The state directory to restore into [default: the daemon's].
    #[arg(long, value_name = "DIR")]
    into: Option<PathBuf>,
    /// Only this repository's jj state (id or id prefix, from the backup);
    /// the database is restored whole either way.
    #[arg(long, value_name = "REPO")]
    repo: Option<String>,
    /// Restore the repository at this directory instead of its registered
    /// root, recreating its working copy if it has none; needs --repo when
    /// the backup has several.
    #[arg(long, value_name = "PATH")]
    root: Option<PathBuf>,
    /// Replace the daemon's current database, and repositories with work
    /// the backup lacks: goes back in time.
    #[arg(long)]
    force: bool,
}

pub(crate) fn run(global: &Global, out: &Out, args: &Args) -> Result<(), CliError> {
    let src = absolute(&args.dir)?;
    let mut command: Vec<OsString> = vec!["restore".into(), src.clone().into()];
    if let Some(into) = &args.into {
        command.extend(["--into".into(), absolute(into)?.into()]);
    }
    if let Some(repo) = &args.repo {
        // One argument, so a value starting with `-` is not read as a flag.
        command.push(format!("--repo={repo}").into());
    }
    if let Some(root) = &args.root {
        command.extend(["--root".into(), absolute(root)?.into()]);
    }
    if args.force {
        command.push("--force".into());
    }
    let bytes = helper::run(global, &command)?;
    let restored: Restored = serde_json::from_slice(&bytes).map_err(|error| CliError::Refused {
        kind: reef_error::ErrorKind::Internal,
        message: format!("read reef-daemon restore's report: {error}"),
        advice: None,
    })?;
    let count = restored.repos.len();
    let but = match restored.damaged.len() + restored.not_restored.len() {
        0 => String::new(),
        1 => ", all but 1 damaged file of the backup".to_owned(),
        files => format!(", all but {files} damaged files of the backup"),
    };
    let note = format!(
        "restored the database and {count} {} from {}{but}; {} active workspaces kept, rematerialized when the daemon starts",
        if count == 1 {
            "repository"
        } else {
            "repositories"
        },
        src.display(),
        restored.workspaces_kept
    );
    out.done(&restored, &note)?;
    for path in &restored.damaged {
        out.error_line(&format!(
            "warning: {path} is damaged and was not restored: the repository's own file was kept. Check it with `git fsck`, and take a new backup"
        ));
    }
    for repo in &restored.missing {
        out.error_line(&format!(
            "warning: repository {} at {} is not in the backup and was not restored: {}",
            repo.id,
            repo.root.display(),
            repo.error
        ));
    }
    for repo in &restored.repos {
        for path in &repo.left_out {
            out.error_line(&format!(
                "warning: repository {} uses {path}, which is not in the backup: it must be where it was",
                repo.id
            ));
        }
        if let Some(holder) = &repo.git_in {
            if restored.repos.iter().any(|other| &other.id == holder) {
                out.note(&format!(
                    "repository {} uses the git directory of repository {holder}, which was restored with it",
                    repo.id
                ));
            } else {
                out.error_line(&format!(
                    "warning: repository {} uses the git directory of repository {holder}, which was not restored: it must be where it was",
                    repo.id
                ));
            }
        }
    }
    for saved in &restored.saved_refs {
        let git = shell_quote(&saved.git_dir);
        let under = &saved.under;
        out.error_line(&format!(
            "warning: {} {} of {} that a restore moved or removed {} kept under {under}: `git --git-dir={git} for-each-ref {under}` lists them, and `git --git-dir={git} branch <new-name> <listed-ref>` brings a commit back. Reef never removes them: once you need none, `git --git-dir={git} for-each-ref --format='delete %(refname)' {under} | git --git-dir={git} update-ref --stdin` does",
            saved.refs,
            if saved.refs == 1 { "ref" } else { "refs" },
            saved.git_dir,
            if saved.refs == 1 { "is" } else { "are" },
        ));
    }
    for warning in &restored.warnings {
        out.error_line(&format!("warning: {warning}"));
    }
    Ok(())
}
