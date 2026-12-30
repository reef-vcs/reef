//! `reef backup` (R1.18, ADR 0020): a consistent copy of the daemon's state
//! into a new or empty directory, taken while agents keep writing. Progress
//! goes to stderr; the result is the backup's manifest.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use reef_api::v1::BackupStep;
use reef_client::ClientError;
use reef_client::backup::{Manifest, RepoManifest};

use super::render::size;
use super::repo::missing;
use super::{CliError, Global, Out, RepoArg, absolute, connect, daemon};

/// The backup's deadline when `--timeout` is not given: it copies every git
/// object, which takes minutes on a large repository.
const BACKUP_TIMEOUT: Duration = Duration::from_hours(1);

/// `reef backup`.
#[derive(Debug, clap::Args)]
#[command(after_help = "Restore with `reef daemon stop && reef restore <dir> --force`.")]
pub(crate) struct Args {
    /// The directory to write the backup to: new, or empty.
    dir: PathBuf,
    /// Only this repository's jj state (id, id prefix, or path); the
    /// daemon's database is copied whole either way [default: every
    /// repository].
    #[arg(long, value_name = "REPO")]
    repo: Option<String>,
}

/// A backup step as the daemon's log names it.
fn step_name(step: BackupStep) -> &'static str {
    match step {
        BackupStep::Sqlite => "sqlite",
        BackupStep::Operations => "operations",
        BackupStep::Objects => "objects",
        BackupStep::Heads => "heads",
        BackupStep::Done => "done",
        BackupStep::Artifacts => "artifacts",
        BackupStep::Unspecified => "unknown",
    }
}

pub(crate) async fn run(global: &Global, out: &Out, args: Args) -> Result<ExitCode, CliError> {
    let ctx = &connect(global, out).await?;
    daemon::refuse_older(ctx).await?;
    let begun = Instant::now();
    let dest = absolute(&args.dir)?;
    let deadline = ctx.timeout_flag.unwrap_or(BACKUP_TIMEOUT);
    let streamed = |repo: String| {
        let dest = &dest;
        async move {
            let mut steps = ctx.client.backup(dest, &repo).await?;
            while let Some(step) = steps.message().await.map_err(ClientError::from)? {
                if step.step() == BackupStep::Done {
                    return Ok(Some(step.manifest_path));
                }
                let what = if step.repo_id.is_empty() {
                    "database".to_owned()
                } else {
                    format!("repo {}", step.repo_id)
                };
                ctx.out.note(&format!(
                    "reef: {what}: {} ({} files, {})",
                    step_name(step.step()),
                    step.files,
                    size(step.bytes)
                ));
            }
            Ok(None)
        }
    };
    let result = match &args.repo {
        Some(repo) => {
            ctx.call_with_repo_within(deadline, &RepoArg::parse(repo)?, streamed)
                .await
        }
        None => ctx.call_within(deadline, streamed(String::new())).await,
    };
    // A partial backup is a result to print, and then a failure.
    let (manifest_path, partial) = match result {
        Ok(Some(manifest_path)) => (PathBuf::from(manifest_path), None),
        Ok(None) => return Err(missing("backup result")),
        Err(error) if error.reason() == reef_api::error::BACKUP_PARTIAL => {
            let path = error.metadata().get("manifest_path").cloned();
            (PathBuf::from(path.unwrap_or_default()), Some(error))
        }
        Err(error) => return Err(error),
    };
    let manifest = Manifest::read(&dest).map_err(|error| CliError::Io {
        op: "read",
        path: manifest_path,
        source: std::io::Error::other(reef_error::ErrorChain(&error).to_string()),
    })?;
    let files: u64 = manifest.repos.iter().map(|repo| repo.files).sum();
    let bytes: u64 =
        manifest.repos.iter().map(|repo| repo.bytes).sum::<u64>() + manifest.sqlite.bytes;
    let count = manifest.repos.len();
    let note = format!(
        "backed up the database and {count} {} ({files} files, {}) to {} in {:.1}s",
        if count == 1 {
            "repository"
        } else {
            "repositories"
        },
        size(bytes),
        dest.display(),
        begun.elapsed().as_secs_f64()
    );
    ctx.out.done(&manifest, &note)?;
    for repo in &manifest.repos {
        for path in &repo.left_out {
            ctx.out.error_line(&left_out_warning(&manifest, repo, path));
        }
    }
    let Some(partial) = partial else {
        return Ok(ExitCode::SUCCESS);
    };
    for repo in &manifest.missing {
        ctx.out.error_line(&format!(
            "error: repository {} at {} was not backed up: {}",
            repo.id,
            repo.root.display(),
            repo.error
        ));
    }
    if let Some(advice) = partial.advice() {
        ctx.out.error_line(&format!("hint: {}", advice.hint));
    }
    Ok(ExitCode::from(partial.exit_code()))
}

/// What to say of `path`, which `repo` uses and its own copy does not hold.
fn left_out_warning(manifest: &Manifest, repo: &RepoManifest, path: &Path) -> String {
    let uses = format!(
        "warning: repository {} at {} uses {}",
        repo.id,
        repo.root.display(),
        path.display()
    );
    // The `.git` of another root that is backed up is in the backup, with that one.
    let held = |other: &&RepoManifest| other.colocated && other.root.join(".git") == path;
    match manifest.repos.iter().find(held) {
        Some(other) => format!(
            "{uses}, which this backup holds with repository {}: a restore needs it there",
            other.id
        ),
        None => format!(
            "{uses}, which is not in the backup: the commits and other git objects there are not backed up, so keep a copy of it; a restore needs it there"
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use reef_client::backup::{Manifest, RepoManifest, SqliteManifest};

    use super::left_out_warning;

    #[test]
    fn a_warning_says_whether_the_backup_holds_what_is_left_out() {
        let repo = |id: &str, root: &str, colocated| RepoManifest {
            id: id.into(),
            root: root.into(),
            jj_repo_path: "/main/.jj/repo".into(),
            colocated,
            op_heads: Vec::new(),
            files: 0,
            bytes: 0,
            pause_ms: 0,
            artifact_files: 0,
            artifact_bytes: 0,
            left_out: Vec::new(),
        };
        let second = repo("second", "/second", false);
        let mut manifest = Manifest {
            version: 1,
            created_at: String::new(),
            daemon_instance_id: String::new(),
            reef_version: String::new(),
            jj_lib_version: String::new(),
            state_dir: "/state".into(),
            repos: vec![second.clone()],
            missing: Vec::new(),
            sqlite: SqliteManifest { pages: 0, bytes: 0 },
            complete: true,
        };
        let git = Path::new("/main/.git");
        let said = left_out_warning(&manifest, &second, git);
        assert!(
            said.contains("git objects there are not backed up"),
            "{said}"
        );
        assert!(said.contains("keep a copy"), "{said}");

        manifest.repos.push(repo("main", "/main", true));
        let said = left_out_warning(&manifest, &second, git);
        assert!(said.contains("holds with repository main"), "{said}");
    }
}
