//! `reef init [PATH]` (R1.27): registers the repository, initializing jj
//! alongside a plain git checkout (R1.25), then writes the agent files
//! ([`crate::agents`]) for the harnesses it finds or is told. It never
//! commits, snapshots, or stages what it writes, and never prompts.
//!
//! `--local` writes for this user alone (#192): nothing git tracks, and
//! Reef's files in the repository listed in git's `info/exclude`. Without
//! it, a file git tracks that `init` writes gets a `hint` and a `next` that
//! names `--local`.
//!
//! `--check` and `--print` write nothing, and so register nothing either;
//! neither needs the daemon. Without registration the repository's root is
//! the nearest directory from PATH up that has `.jj` or `.git`, else PATH
//! itself (a Reef workspace has neither).

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use reef_api::v1::IfNotJj;
use reef_client::json::{Registration, Repository};
use reef_error::Advice;
use reef_error::ErrorKind;
use serde::Serialize;

use super::out::{TextRender, shell_line};
use super::{CliError, Global, Out, Output, REGISTER_TIMEOUT, absolute, connect, guide, repo};
use crate::agents::{self, Action, Agent, FileAction, FileError, Git, Guide, Harness, Scope};

/// `reef init`.
#[expect(clippy::struct_excessive_bools, reason = "clap flags")]
#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// A path inside the repository.
    #[arg(default_value = ".")]
    path: PathBuf,
    /// Which harnesses to write for, besides `AGENTS.md`: `auto` (those the
    /// repository has files for, and the agent running this when Reef
    /// recognizes it), `all`, `none`, or a list.
    #[arg(
        long,
        value_enum,
        value_delimiter = ',',
        default_value = "auto",
        value_name = "AGENTS"
    )]
    agents: Vec<Agents>,
    /// Also write each selected agent's user-level files (its skill, its
    /// MCP entry) in the home directory.
    #[arg(long)]
    user: bool,
    /// Write only files git does not show, for you alone: each agent's
    /// untracked or user-level files, never a file git tracks, and Reef's
    /// own files in the repository listed in git's `info/exclude`.
    #[arg(long, conflicts_with = "print")]
    local: bool,
    /// Write nothing; exit 3 if a file is missing or stale.
    #[arg(long, conflicts_with = "print")]
    check: bool,
    /// Write nothing; print the `AGENTS.md` section to paste elsewhere.
    #[arg(long)]
    print: bool,
}

impl Args {
    /// `--print` prints Markdown as text even on a pipe, like the guide.
    pub(crate) fn prints_text(&self) -> bool {
        self.print
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum Agents {
    // Not doc comments, which `--help` would list.
    Auto,
    All,
    None,
    Claude,
    Cursor,
    Mcp,
    Codex,
    Opencode,
}

/// The JSON result.
#[derive(Serialize, schemars::JsonSchema)]
#[schemars(rename = "cli.InitJson")]
pub(crate) struct InitJson {
    /// The repository registration found or made; null when it was not
    /// asked for.
    registered: Option<Repository>,
    files: Vec<FileJson>,
    /// Set when `reef init` wrote files git tracks: committing them sets
    /// Reef up for everyone in the repository, and `next` for this user
    /// only. With `--local`, set when git still shows a file it wrote, and
    /// why.
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
    /// `reef init --local`, with `hint`.
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<Vec<String>>,
}

#[derive(Serialize, schemars::JsonSchema)]
#[schemars(rename = "cli.FileJson")]
pub(crate) struct FileJson {
    path: String,
    action: &'static str,
    reason: Option<String>,
    /// Whether git tracks the file. Always false for `--check` without
    /// `--local`, which does not ask git.
    tracked: bool,
    /// For text output: relative to the root.
    #[serde(skip)]
    shown: String,
}

impl TextRender for InitJson {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        for file in &self.files {
            match &file.reason {
                Some(reason) => writeln!(w, "{} {} ({reason})", file.action, file.shown)?,
                None => writeln!(w, "{} {}", file.action, file.shown)?,
            }
        }
        if let Some(hint) = &self.hint {
            writeln!(w, "hint: {hint}")?;
        }
        if let Some(next) = &self.next {
            writeln!(w, "next: {}", shell_line(next))?;
        }
        Ok(())
    }
}

/// `--print`'s JSON form.
#[derive(Serialize, schemars::JsonSchema)]
#[schemars(rename = "cli.PrintJson")]
pub(crate) struct PrintJson {
    section: String,
}

pub(crate) async fn run(global: &Global, out: &Out, args: Args) -> Result<(), CliError> {
    let version = env!("CARGO_PKG_VERSION");
    let long = guide::long();
    let guide = Guide {
        short: guide::short(),
        long: &long,
    };
    if args.print {
        let section = agents::render(Harness::AgentsMd, &guide, version);
        return match out.mode() {
            Output::Text => out.raw(format!("{section}\n").as_bytes()),
            Output::Json | Output::Brief => out.json_only(&PrintJson { section }),
        };
    }
    let harnesses = harnesses(&args)?;
    let named = harnesses.is_some() || args.user;
    let path = absolute(&args.path)?;
    let (registered, root) = if args.check || global.no_register {
        (None, find_root(&path)?)
    } else {
        // Registering initializes jj, so `--local` fails first.
        if args.local {
            local_git(&canonical(&find_root(&path)?)?)?;
        }
        let repo = register(global, out, &path).await?;
        let root = PathBuf::from(&repo.root);
        (Some(repo), root)
    };
    let root = canonical(&root)?;
    let home = agents::Home::from_env(|name| std::env::var_os(name));
    if args.user && home.is_none() {
        return Err(CliError::Usage(
            "--user writes under the home directory, and HOME is not set".to_owned(),
        ));
    }
    // `--check` goes by the files alone, so its answer is the same whatever
    // agent runs it; a write from an agent left its files on disk.
    let running = if args.check {
        Vec::new()
    } else {
        agents::running(|name| std::env::var_os(name))
    };
    let used = home.as_ref().filter(|_| args.user || args.local);
    let harnesses = harnesses.unwrap_or_else(|| agents::detect(&root, used, args.user, &running));
    let local = if args.local {
        Some(local_git(&root)?)
    } else {
        None
    };
    let scope = match &local {
        Some(git) => Scope::Local { git, named },
        None => Scope::Shared,
    };
    let mut plan = agents::plan(&root, home.as_ref(), &harnesses, &guide, version, scope)?;
    if !args.local && !args.check {
        // Plain init asks git only for the hint, so a git that cannot
        // answer does not fail it. A root with no `.git` has no git to ask.
        let tracked = match Git::open(&root)? {
            Ok(git) => agents::track(&git, &mut plan).map_err(|error| error.source.to_string()),
            Err(why) if root.join(".git").exists() => Err(why),
            Err(_) => Ok(()),
        };
        if let Err(why) = tracked {
            out.note(&format!(
                "reef: could not ask git which files it tracks: {why}"
            ));
        }
    }
    let mut shown = Vec::new();
    if args.check {
        check(&plan, &root, &args, global)?;
    } else {
        agents::apply(&plan)?;
        if let Some(git) = &local {
            shown = agents::shown(git, &plan)?;
        }
    }
    let (hint, next) = tracked_notice(&plan, &root, &args, global).unzip();
    let hint = shown_notice(&shown, &root).or(hint);
    out.object(&InitJson {
        registered,
        files: plan.iter().map(|file| file_json(file, &root)).collect(),
        hint,
        next,
    })?;
    if !args.check && plan.iter().any(|file| file.contents.is_some()) {
        out.note(if args.local && shown.is_empty() {
            "reef: files written, and git shows none of them"
        } else {
            "reef: files written, not committed"
        });
    }
    if !args.check
        && let Some(home) = &home
    {
        for note in agents::duplicate_server_notes(home, &root, &plan) {
            out.note(&format!("reef: {note}"));
        }
    }
    Ok(())
}

/// The hint and `next` when `plan` writes files git tracks: the hint names
/// them and the repository files it creates that git does not track and
/// `--local` does not write, which git would go on showing unless deleted.
fn tracked_notice(
    plan: &[FileAction],
    root: &Path,
    args: &Args,
    global: &Global,
) -> Option<(String, Vec<String>)> {
    let names = |keep: &dyn Fn(&FileAction) -> bool| {
        plan.iter()
            .filter(|file| keep(file))
            .map(|file| agents::display(&file.path, root))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let tracked = names(&|file| file.tracked && file.contents.is_some());
    if tracked.is_empty() {
        return None;
    }
    let created = names(&|file| {
        file.action == Action::Write
            && !file.tracked
            && file.target.starts_with(root)
            && !agents::local_keeps(&file.path, root)
    });
    let delete = if created.is_empty() {
        String::new()
    } else {
        format!(" Delete {created}.")
    };
    let hint = format!(
        "git tracks {tracked}, so committing these edits sets Reef up for everyone who works \
         in this repository. To set it up for yourself only, undo this run's edits to them.\
         {delete} Then run reef init --local."
    );
    let mut next = rerun(args, global);
    next.push("--local".to_owned());
    Some((hint, next))
}

/// The git working tree whose top is `root` (canonical), whose
/// `info/exclude` `--local` lists Reef's files in.
fn local_git(root: &Path) -> Result<Git, CliError> {
    Git::open(root)?.map_err(|why| {
        CliError::Usage(format!(
            "--local lists Reef's files in git's info/exclude, and git found no working tree \
             whose top is {}: {why}",
            root.display()
        ))
    })
}

/// `--local`'s hint when git still shows files it wrote, which `shown`
/// lists with the rule that un-ignores each.
fn shown_notice(shown: &[(PathBuf, String)], root: &Path) -> Option<String> {
    if shown.is_empty() {
        return None;
    }
    let listed: Vec<String> = shown
        .iter()
        .map(|(path, why)| format!("{} ({why})", agents::display(path, root)))
        .collect();
    let them = if listed.len() == 1 { "it" } else { "them" };
    Some(format!(
        "git still shows {}: a .gitignore rule outranks info/exclude, so git and Reef's \
         snapshots show {them}",
        listed.join(", ")
    ))
}

/// The harnesses `--agents` and `--user` name, or None for `auto`, which
/// needs the root to look at.
fn harnesses(args: &Args) -> Result<Option<Vec<Harness>>, CliError> {
    let only = |name: &str| {
        CliError::Usage(format!(
            "--agents {name} cannot be combined with other values"
        ))
    };
    let mut list = Vec::new();
    let mut user = Vec::new();
    let add = |agent: Agent, list: &mut Vec<Harness>, user: &mut Vec<Harness>| {
        list.extend_from_slice(agents::harnesses(agent));
        user.extend_from_slice(agents::user_harnesses(agent));
    };
    for &agents in &args.agents {
        let single = matches!(agents, Agents::Auto | Agents::All | Agents::None);
        if single && args.agents.len() > 1 {
            return Err(only(match agents {
                Agents::Auto => "auto",
                Agents::All => "all",
                _ => "none",
            }));
        }
        match agents {
            Agents::Auto => return Ok(None),
            Agents::None => {}
            Agents::All => {
                list.extend(agents::all());
                for sign in agents::SIGNS {
                    user.extend_from_slice(agents::user_harnesses(sign.agent));
                }
            }
            Agents::Claude => add(Agent::ClaudeCode, &mut list, &mut user),
            Agents::Cursor => add(Agent::Cursor, &mut list, &mut user),
            Agents::Codex => add(Agent::Codex, &mut list, &mut user),
            Agents::Opencode => add(Agent::Opencode, &mut list, &mut user),
            Agents::Mcp => list.push(Harness::McpJson),
        }
    }
    if !list.is_empty() && list[0] != Harness::AgentsMd {
        list.insert(0, Harness::AgentsMd);
    }
    if args.user {
        list.extend(user);
    }
    let mut unique = Vec::new();
    for harness in list {
        if !unique.contains(&harness) {
            unique.push(harness);
        }
    }
    Ok(Some(unique))
}

/// Registers the repository containing `path` as `repo register` does,
/// with the stderr line implicit registration prints. Already registered
/// is not a failure here.
async fn register(global: &Global, out: &Out, path: &Path) -> Result<Repository, CliError> {
    let ctx = connect(global, out).await?;
    let response = ctx
        .call_within(
            ctx.timeout_flag.unwrap_or(REGISTER_TIMEOUT),
            ctx.client
                .register_repository_taking_in_git(path, IfNotJj::InitAlongsideGit),
        )
        .await?;
    let done = Registration::of(&response).ok_or_else(|| repo::missing("repository"))?;
    if response.initialized_jj {
        out.note(&format!(
            "reef: registered {} and initialized jj alongside git",
            done.repository.root
        ));
    } else if !response.already_registered {
        out.note(&format!("reef: registered {}", done.repository.root));
    } else if let Some(taken_in) = done.taken_in().filter(|_| done.changed()) {
        out.note(&format!("reef: {taken_in}"));
    }
    Ok(done.repository)
}

/// The nearest directory from `path` up with `.jj` or `.git`, else `path`.
fn find_root(path: &Path) -> Result<PathBuf, CliError> {
    if !path.exists() {
        return Err(CliError::Io {
            op: "find",
            path: path.to_owned(),
            source: io::ErrorKind::NotFound.into(),
        });
    }
    Ok(path
        .ancestors()
        .find(|dir| dir.join(".jj").exists() || dir.join(".git").exists())
        .unwrap_or(path)
        .to_owned())
}

fn canonical(path: &Path) -> Result<PathBuf, CliError> {
    path.canonicalize().map_err(|source| CliError::Io {
        op: "resolve",
        path: path.to_owned(),
        source,
    })
}

/// `--check`: fails with the files `reef init` would write, and the `reef
/// init` that writes them.
fn check(plan: &[FileAction], root: &Path, args: &Args, global: &Global) -> Result<(), CliError> {
    let stale: Vec<String> = plan
        .iter()
        .filter_map(|file| {
            let why = match file.action {
                Action::Write => "missing",
                Action::Update => "stale",
                Action::Unchanged | Action::Skip(_) => return None,
            };
            Some(format!("{} ({why})", agents::display(&file.path, root)))
        })
        .collect();
    if stale.is_empty() {
        return Ok(());
    }
    let next = rerun(args, global);
    let advice = if args.local {
        "Run reef init --local to write them."
    } else {
        "Run reef init to write them, then commit them."
    };
    Err(CliError::Refused {
        kind: ErrorKind::NotFound,
        message: format!("agent files are not current: {}", stale.join(", ")),
        advice: Some(Advice::run(advice, next)),
    })
}

/// The `reef init` that writes what this one was asked for: the same
/// root, agents, and scope, without `--check`.
fn rerun(args: &Args, global: &Global) -> Vec<String> {
    let mut next = vec!["reef".to_owned(), "init".to_owned()];
    if global.no_register {
        next.push("--no-register".to_owned());
    }
    if args.path != Path::new(".") {
        next.push(args.path.display().to_string());
    }
    if args.agents != [Agents::Auto] {
        let names: Vec<_> = args
            .agents
            .iter()
            .filter_map(clap::ValueEnum::to_possible_value)
            .map(|value| value.get_name().to_owned())
            .collect();
        next.extend(["--agents".to_owned(), names.join(",")]);
    }
    if args.user {
        next.push("--user".to_owned());
    }
    if args.local {
        next.push("--local".to_owned());
    }
    next
}

fn file_json(file: &FileAction, root: &Path) -> FileJson {
    FileJson {
        path: file.path.display().to_string(),
        action: file.action.done(),
        reason: file.action.reason().map(str::to_owned),
        tracked: file.tracked,
        shown: agents::display(&file.path, root),
    }
}

impl From<FileError> for CliError {
    fn from(error: FileError) -> Self {
        CliError::Io {
            op: error.op,
            path: error.path,
            source: error.source,
        }
    }
}
