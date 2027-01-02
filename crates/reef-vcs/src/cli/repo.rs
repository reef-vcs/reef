//! `reef repo register | list | forget | migrate | export`.

use std::collections::BTreeMap;
use std::io::{self, IsTerminal as _, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use reef_api::v1::export_repository_response::Event as ExportEvent;
use reef_api::v1::migrate_repository_response::Event;
use reef_api::v1::{ExportRepositoryRequest, ExportStep, IfNotJj, MigrateAction, MigrateStep};
use reef_client::ClientError;
use reef_client::json::{
    ExportLeftOut, MigrationCheck, Registration, Repository, RepositoryExport, human_bytes,
};
use reef_error::{Advice, ErrorKind};

use super::out::{Out, TextRender, block};
use super::{CliError, Ctx, REGISTER_TIMEOUT, RepoArg, absolute};

/// The check's deadline when `--timeout` is not given: it converts the whole
/// repository, which takes minutes on a large one.
const MIGRATE_TIMEOUT: Duration = Duration::from_hours(1);

/// An export's deadline when `--timeout` is not given: it reads and writes
/// the whole history, twice.
const EXPORT_TIMEOUT: Duration = Duration::from_hours(4);

/// The most entries of a list an export prints as text; `-o json` has all.
const LISTED: usize = 10;

/// How often a check's or an export's progress is a new line when stderr is
/// no terminal.
const PROGRESS_LINES: Duration = Duration::from_secs(5);

/// The API revision from which a daemon looks in git when a repository is
/// registered again.
const LOOKS_IN_GIT: u32 = 85;

/// `reef repo`.
#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    #[command(subcommand)]
    command: RepoCommand,
}

impl Args {
    /// Whether this registers or forgets a repository, which are ADMIN
    /// RPCs.
    pub(crate) fn is_admin(&self) -> bool {
        matches!(
            self.command,
            RepoCommand::Register { .. }
                | RepoCommand::Forget { .. }
                | RepoCommand::Migrate { .. }
                | RepoCommand::Export { .. }
        )
    }
}

#[derive(Debug, clap::Subcommand)]
enum RepoCommand {
    /// Register the repository containing PATH (default: the current directory).
    ///
    /// A git checkout without jj gets jj alongside git first: a `.jj`
    /// directory and a `/.jj/` line in `.git/info/exclude`. A second run
    /// takes in git's new branches, tags and `HEAD`, and exits 0.
    Register {
        /// A path inside the repository.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Refuse a repository that is not a jj repository yet instead of
        /// initializing jj alongside git.
        #[arg(long)]
        no_init: bool,
    },
    /// List registered repositories.
    #[command(visible_alias = "ls")]
    List,
    /// Say whether a repository can move to Reef's own format
    /// (experimental).
    ///
    /// Experimental until R4.16: no command migrates one yet, and a migrated repository could not
    /// publish or fetch with git. `--check` changes nothing: it converts into a staging directory,
    /// reads that back, removes it, and says what stands in the way and what would be lost.
    #[command(
        after_help = "It exits 0 when the answer is no too: read `ready`. `jj` commands that snapshot wait \
                      while it runs.\n\nExample: reef repo migrate --check"
    )]
    Migrate {
        /// Check only. Required: no command migrates yet.
        #[arg(long)]
        check: bool,
        /// A repository id, id prefix, or path inside its root.
        #[arg(default_value = ".")]
        repo: String,
    },
    /// Write a Reef-backend repository out as a new bare git repository,
    /// which needs nothing of Reef to use.
    ///
    /// The default bookmark, every landing destination, every bookmark whose
    /// commit is on a git remote and each `--bookmark` go out, with the tags
    /// in their history. Every other branch is listed as left out, so no
    /// draft leaves unasked. A git-backed repository is ordinary git
    /// already: this says how to push it.
    #[command(
        after_help = "An export is always a new directory. To bring an older copy up to date, \
                      export to another and `git push` from it. docs/leaving.md says what comes \
                      along and what does not.\n\nExample: reef repo export ../repo.git \
                      --bookmark feature"
    )]
    Export {
        /// Where to make it: a path with nothing there, in a directory that
        /// is there.
        dir: PathBuf,
        /// A repository id, id prefix, or path inside its root.
        #[arg(long, default_value = ".")]
        repo: String,
        /// Export this bookmark too (repeatable).
        #[arg(long = "bookmark", value_name = "NAME")]
        bookmarks: Vec<String>,
        /// The git repository this was migrated from, for its annotated tags
        /// (default: found by itself on the machine that migrated).
        #[arg(long, value_name = "DIR")]
        from_git: Option<PathBuf>,
    },
    /// Unregister a repository; refused while it has active workspaces.
    Forget {
        /// A repository id, id prefix, or path inside its root.
        repo: String,
    },
}

pub(crate) async fn run(ctx: &Ctx, args: Args) -> Result<(), CliError> {
    match args.command {
        RepoCommand::Register { path, no_init } => {
            let path = absolute(&path)?;
            let if_not_jj = if no_init {
                IfNotJj::Fail
            } else {
                IfNotJj::InitAlongsideGit
            };
            let deadline = ctx.timeout_flag.unwrap_or(REGISTER_TIMEOUT);
            let response = ctx
                .call_within(
                    deadline,
                    ctx.client
                        .register_repository_taking_in_git(&path, if_not_jj),
                )
                .await?;
            let done = Registration::of(&response).ok_or_else(|| missing("repository"))?;
            if response.initialized_jj {
                ctx.out.note(&format!(
                    "reef: initialized jj alongside git in {}",
                    done.repository.root
                ));
            }
            if let Some(taken_in) = done.taken_in() {
                // An older daemon's answer reads as nothing new.
                let looked = done.changed()
                    || !ctx
                        .call(ctx.client.daemon_status(true))
                        .await
                        .is_ok_and(|daemon| daemon.api_revision < LOOKS_IN_GIT);
                ctx.out.note(&if looked {
                    format!("reef: {taken_in}")
                } else {
                    "reef: already registered; the daemon is older than this `reef` and did not \
                     look in git. Restart it (`reef daemon stop`), then run this again"
                        .to_owned()
                });
            }
            ctx.out.object(&done)
        }
        RepoCommand::List => {
            let repos = ctx.call(ctx.client.list_repositories()).await?;
            let repos: Vec<Repository> = repos.iter().map(Repository::from).collect();
            ctx.out.list(&repos)
        }
        RepoCommand::Migrate { check, repo } => migrate(ctx, check, &repo).await,
        RepoCommand::Export {
            dir,
            repo,
            bookmarks,
            from_git,
        } => {
            let request = ExportRepositoryRequest {
                repo: RepoArg::parse(&repo)?.text(),
                dir: utf8(&dir)?,
                bookmarks,
                from_git: from_git
                    .map(|path| utf8(&path))
                    .transpose()?
                    .unwrap_or_default(),
            };
            export(ctx, request).await
        }
        RepoCommand::Forget { repo } => {
            let response = ctx
                .call(ctx.client.forget_repository(&RepoArg::parse(&repo)?.text()))
                .await?;
            let repo = response
                .repository
                .as_ref()
                .map(Repository::from)
                .ok_or_else(|| missing("repository"))?;
            let note = format!("forgot {}", repo.id);
            ctx.out.done(&repo, &note)
        }
    }
}

async fn migrate(ctx: &Ctx, check: bool, repo: &str) -> Result<(), CliError> {
    if !check {
        return Err(CliError::Refused {
            kind: ErrorKind::Unsupported,
            message: "no command migrates a repository yet (experimental until R4.16)".to_owned(),
            advice: Some(Advice::run(
                "`--check` says whether the repository could be migrated.",
                ["reef", "repo", "migrate", "--check", repo],
            )),
        });
    }
    // Not `call_with_repo_within`, which registers an unregistered
    // repository: a check changes nothing.
    let repo = RepoArg::parse(repo)?.text();
    let deadline = ctx.timeout_flag.unwrap_or(MIGRATE_TIMEOUT);
    // Sizing and planning report no progress, and take a while on a large
    // repository.
    ctx.out
        .note("reef: sizing the repository and planning the check");
    let mut shown = ProgressLine::new(io::stderr().is_terminal());
    let found = ctx
        .call_within_as(deadline, |after| CliError::CheckTimeout { after }, async {
            let mut events = ctx
                .client
                .migrate_repository(&repo, MigrateAction::Check)
                .await?;
            while let Some(response) = events.message().await.map_err(ClientError::from)? {
                match response.event {
                    Some(Event::Progress(progress)) => shown.show(
                        &ctx.out,
                        &format!(
                            "reef: {}: {}/{}",
                            step_name(progress.step()),
                            progress.done,
                            progress.total
                        ),
                    ),
                    Some(Event::Check(found)) => return Ok(Some(found)),
                    None => {}
                }
            }
            Ok(None)
        })
        .await;
    shown.end(&ctx.out);
    let found = found?.ok_or_else(|| missing("result of the check"))?;
    ctx.out.object(&MigrationCheck::from(found))
}

/// `path` from the caller's directory, as the daemon takes it.
fn utf8(path: &Path) -> Result<String, CliError> {
    let path = absolute(path)?;
    path.to_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| CliError::Usage(format!("the path {} is not UTF-8", path.display())))
}

async fn export(ctx: &Ctx, request: ExportRepositoryRequest) -> Result<(), CliError> {
    let deadline = ctx.timeout_flag.unwrap_or(EXPORT_TIMEOUT);
    let mut shown = ProgressLine::new(io::stderr().is_terminal());
    // Not `call_with_repo_within`, which registers an unregistered
    // repository: an export changes nothing of one.
    let made = ctx
        .call_within_as(deadline, |after| CliError::ExportTimeout { after }, async {
            let mut events = ctx.client.export_repository(request).await?;
            let mut listings = Vec::new();
            while let Some(response) = events.message().await.map_err(ClientError::from)? {
                match response.event {
                    Some(ExportEvent::Progress(progress)) => {
                        let text = match progress.step() {
                            ExportStep::ReadingBack => {
                                format!("reef: reading back: {}/{}", progress.done, progress.total)
                            }
                            _ => format!("reef: writing objects: {}", progress.done),
                        };
                        shown.show(&ctx.out, &text);
                    }
                    Some(ExportEvent::Listing(listing)) => listings.push(listing),
                    Some(ExportEvent::Export(summary)) => {
                        return Ok(Some(RepositoryExport::of(summary, listings)));
                    }
                    None => {}
                }
            }
            Ok(None)
        })
        .await;
    shown.end(&ctx.out);
    ctx.out.object(&made?.ok_or_else(|| missing("export"))?)
}

/// A check's or an export's progress on stderr: on a terminal, one line rewritten in place;
/// otherwise a line at most every [`PROGRESS_LINES`].
struct ProgressLine {
    terminal: bool,
    last: Option<Instant>,
}

impl ProgressLine {
    fn new(terminal: bool) -> Self {
        Self {
            terminal,
            last: None,
        }
    }

    fn show(&mut self, out: &Out, text: &str) {
        if self.terminal {
            out.rewrite(text);
        } else if self
            .last
            .is_none_or(|last| last.elapsed() >= PROGRESS_LINES)
        {
            out.note(text);
        } else {
            return;
        }
        self.last = Some(Instant::now());
    }

    /// Ends the rewritten line, if there is one.
    fn end(&self, out: &Out) {
        if self.terminal && self.last.is_some() {
            out.note("");
        }
    }
}

fn step_name(step: MigrateStep) -> &'static str {
    match step {
        MigrateStep::Objects => "converting objects",
        MigrateStep::Operations => "rewriting operations",
        MigrateStep::ReadBack => "reading back",
        MigrateStep::Unspecified => "checking",
    }
}

impl TextRender for MigrationCheck {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        block(
            w,
            &[
                ("repo", self.repo_id.clone()),
                ("ready", if self.ready { "yes" } else { "no" }.to_owned()),
                (
                    "fully checked",
                    if self.fully_checked { "yes" } else { "no" }.to_owned(),
                ),
                ("free", human_bytes(self.free_bytes)),
                ("required", human_bytes(self.required_bytes)),
            ],
        )?;
        for blocker in &self.blockers {
            writeln!(w, "blocker {}: {}", blocker.reason, blocker.message)?;
            if let Some(next) = &blocker.next {
                writeln!(w, "  next: {next}")?;
            }
        }
        if let Some(losses) = &self.losses {
            let lost = [
                ("conflicted commits", losses.conflicted_commits, &[][..]),
                (
                    "commits whose git id will not resolve",
                    losses.unresolved_commit_count,
                    &losses.unresolved_commits,
                ),
                (
                    "trees whose git id will not resolve",
                    losses.unresolved_tree_count,
                    &losses.unresolved_trees,
                ),
                (
                    "messages and signatures of annotated tags",
                    losses.annotated_tag_count,
                    &losses.annotated_tags,
                ),
                (
                    "note refs left in git",
                    losses.note_ref_count,
                    &losses.note_refs,
                ),
                (
                    "LFS pointers, whose content is not stored",
                    losses.lfs_pointers,
                    &[][..],
                ),
                (
                    "git refs jj never imports, left in git",
                    losses.git_only_ref_count,
                    &losses.git_only_refs,
                ),
            ];
            for (what, count, listed) in lost {
                if count > 0 {
                    writeln!(w, "loses: {what}: {count}")?;
                    for item in listed {
                        writeln!(w, "  {item}")?;
                    }
                    let shown = u64::try_from(listed.len()).unwrap_or(u64::MAX);
                    if shown > 0 && count > shown {
                        writeln!(w, "  and {} more", count - shown)?;
                    }
                }
            }
            if let Some(note) = &losses.unresolved_commits_note {
                writeln!(w, "note: {note}")?;
            }
            for entry in &losses.not_carried {
                writeln!(w, "loses: `.jj/repo/{entry}`")?;
            }
        }
        for name in &self.unimported_git_refs {
            writeln!(w, "not imported: {name}")?;
        }
        for warning in &self.warnings {
            writeln!(w, "warning: {warning}")?;
        }
        writeln!(
            w,
            "experimental until R4.16; no command migrates a repository yet"
        )
    }
}

/// Why an export left a ref out, as a person reads it.
fn reason_words(reason: &str) -> &str {
    match reason {
        "not_asked" => "not a branch an export takes by itself: `--bookmark <name>` adds one",
        "not_in_originals" => {
            "not a branch an export takes by itself, and in no git repository here: \
             `--bookmark <name>` adds one"
        }
        "outside_history" => "tags of commits that no exported branch has",
        "no_tag" => "tags of commits that the repository has no tag for",
        "conflicted" => "conflicted, so at no one commit",
        "symbolic" => "names of other refs",
        "unreadable" => "cannot be read whole",
        "not_utf8" => "names that are not UTF-8",
        "not_branch_or_tag" => "neither a branch nor a tag, such as a remote's branch or a note",
        "kept_by_jj" => "the refs jj keeps commits by, drafts among them",
        other => other,
    }
}

/// The first [`LISTED`] of `names`, each on its own line, and how many more
/// there are.
fn names_of(w: &mut dyn Write, names: &[String]) -> io::Result<()> {
    for name in names.iter().take(LISTED) {
        writeln!(w, "  {name}")?;
    }
    if names.len() > LISTED {
        writeln!(
            w,
            "  and {} more (`-o json` lists them all)",
            names.len() - LISTED
        )?;
    }
    Ok(())
}

impl TextRender for RepositoryExport {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        block(
            w,
            &[
                ("repo", self.repo_id.clone()),
                ("exported to", self.dir.clone()),
                (
                    "originals",
                    self.from_git.clone().unwrap_or_else(|| "none".to_owned()),
                ),
                ("commits", self.commits.to_string()),
                ("trees", self.trees.to_string()),
                ("files", self.blobs.to_string()),
                ("tag objects", self.tag_objects.to_string()),
                ("pack", human_bytes(self.pack_bytes)),
            ],
        )?;
        writeln!(w, "written: {} branches and tags", self.refs.len())?;
        let refs: Vec<String> = self
            .refs
            .iter()
            .map(|found| format!("{} {}", found.name, found.id))
            .collect();
        names_of(w, &refs)?;
        if !self.plain_tags.is_empty() {
            writeln!(
                w,
                "plain tags: {}. If one had a message or a signature, it is not here: the \
                 machine that migrated this repository has the original",
                self.plain_tags.len()
            )?;
            names_of(w, &self.plain_tags)?;
        }
        let mut left: BTreeMap<&str, Vec<&ExportLeftOut>> = BTreeMap::new();
        for found in &self.left_out {
            left.entry(&found.reason).or_default().push(found);
        }
        for (reason, found) in left {
            let count: u64 = found.iter().map(|left| left.count.unwrap_or(1)).sum();
            writeln!(w, "left out: {count}: {}", reason_words(reason))?;
            let names: Vec<String> = found.iter().map(|left| left.name.clone()).collect();
            names_of(w, &names)?;
        }
        if self.lfs_pointers > 0 {
            writeln!(
                w,
                "LFS: {} files are Git LFS pointers. The files they stand for are not in the \
                 export: send them with `git lfs push` from where you have them",
                self.lfs_pointers
            )?;
        }
        if self.changed_change_ids > 0 {
            writeln!(
                w,
                "change ids: {} commits show another change id in git than here",
                self.changed_change_ids
            )?;
        }
        for path in &self.unfinished {
            writeln!(
                w,
                "unfinished: {path} is an export that did not finish, or one still being \
                 written: delete it when no export is"
            )?;
        }
        writeln!(w, "next: {}", self.push)?;
        writeln!(
            w,
            "To bring an older copy up to date, export to a new directory and push from it."
        )
    }
}

/// A response without a field the daemon always sets.
pub(crate) fn missing(field: &str) -> CliError {
    CliError::Refused {
        kind: ErrorKind::Internal,
        message: format!("the daemon's answer has no {field}"),
        advice: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Text cuts a long list and says how many there are; JSON has them all.
    #[test]
    fn a_long_list_is_cut_in_text() {
        let summary = reef_api::v1::RepositoryExport {
            dir: "/it's here".to_owned(),
            ..Default::default()
        };
        let listing = reef_api::v1::ExportListing {
            plain_tags: (0..25).map(|n| format!("release-{n:02}")).collect(),
            ..Default::default()
        };
        let export = RepositoryExport::of(summary, vec![listing]);
        let mut text = Vec::new();
        export.render(&mut text).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("plain tags: 25."), "{text}");
        assert!(text.contains("release-09\n  and 15 more"), "{text}");
        assert!(!text.contains("release-10"), "{text}");
        assert!(
            text.contains(r"next: git -C '/it'\''s here' push <url>"),
            "{text}"
        );
        assert_eq!(export.plain_tags.len(), 25);
    }
}
