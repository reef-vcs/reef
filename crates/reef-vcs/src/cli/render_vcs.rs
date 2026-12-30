//! Text forms of the VCS commands' output (R2.27): short, one record per
//! line where there is a list, no colors, no pager. Changes are shown by 12
//! reverse-hex characters, commits and operations by 12 hex. The lists are
//! not tables, so they print through wrappers that serialize as their one
//! field.

use std::fmt::Write as _;
use std::io::{self, Write};

use reef_api::v1::DiffFormat;
use reef_client::json::{
    Change, ChangeSummary, Diff, FileChange, FileDiff, FileEntry, FileRead, History, HistoryChange,
    LogEntry, Operation, Presence, PresenceEvent, RepoStatus,
};
use serde::Serialize;

use super::out::{TextRender, block};

/// Ids in text: changes by reverse hex, commits and operations by hex.
const ID_WIDTH: usize = 12;

fn short(id: &str) -> String {
    id.chars().take(ID_WIDTH).collect()
}

/// A description's first line, or `(no description)`.
fn first_line(description: &str) -> &str {
    match description.lines().next() {
        Some(line) if !line.trim().is_empty() => line,
        _ => "(no description)",
    }
}

/// `<change> <commit> <first line>`.
fn change_line(change: &Change) -> String {
    format!(
        "{} {} {}",
        short(&change.change_id_reverse_hex),
        short(&change.commit_id),
        first_line(&change.description)
    )
}

/// `M path`, `R old -> new`, and the like.
fn file_change_line(file: &FileChange) -> String {
    let letter = match file.kind.as_deref() {
        Some("added") => "A",
        Some("modified") => "M",
        Some("deleted") => "D",
        Some("renamed") => "R",
        Some("copied") => "C",
        _ => "?",
    };
    match &file.old_path {
        Some(old) => format!("{letter} {old} -> {}", file.path),
        None => format!("{letter} {}", file.path),
    }
}

/// `@` when `workspace` is on the change, else a space; the change, the
/// commit, bookmarks, markers, and the description's first line.
fn log_line(entry: &LogEntry, workspace: &str) -> String {
    let change = &entry.change;
    let at = if !workspace.is_empty() && change.workspace_ids.iter().any(|id| id == workspace) {
        "@"
    } else {
        " "
    };
    let mut words = vec![
        at.to_owned(),
        short(&change.change_id_reverse_hex),
        short(&change.commit_id),
    ];
    words.extend(change.bookmarks.iter().cloned());
    for (set, marker) in [
        (change.conflict, "conflict"),
        (change.divergent, "divergent"),
        (change.empty, "empty"),
        (change.immutable, "immutable"),
        (change.hidden, "hidden"),
    ] {
        if set {
            words.push(marker.to_owned());
        }
    }
    // A recorded lifecycle (R3.09): `proposed`, `amended`.
    if let Some(lifecycle) = change.lifecycle.as_ref().filter(|l| l.recorded) {
        words.push(lifecycle.state.clone());
        if lifecycle.amended {
            words.push("amended".to_owned());
        }
    }
    words.push(first_line(&change.description).to_owned());
    words.join(" ")
}

/// `At operation <12 hex>`, with ` (<ended_at>)` when known: the first line
/// of text read at an operation the request named (#126). Reads at head
/// print no such line.
fn at_operation_line(w: &mut dyn Write, id: &str, ended_at: Option<&str>) -> io::Result<()> {
    match ended_at {
        Some(at) => writeln!(w, "At operation {} ({at})", short(id)),
        None => writeln!(w, "At operation {}", short(id)),
    }
}

/// `reef status`: the status, and whether the request named the operation
/// it was read at (`--at-op`, `--at`), which text then names first.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub(crate) struct StatusText {
    pub(crate) status: RepoStatus,
    #[serde(skip)]
    pub(crate) named: bool,
}

impl TextRender for StatusText {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let status = &self.status;
        if self.named && !status.at_operation.is_empty() {
            // The repository's last operation is the one read at.
            let ended_at = status
                .repository_status
                .as_ref()
                .and_then(|repo| repo.last_operation.as_ref())
                .filter(|op| op.id == status.at_operation)
                .and_then(|op| op.ended_at.as_deref());
            at_operation_line(w, &status.at_operation, ended_at)?;
        }
        status.render(w)
    }
}

/// A workspace carrying an undone-operation mark (R3.26), in one line.
fn undone_line(undone: &reef_client::json::UndoneOperation) -> String {
    format!(
        "Undone: operation {} below it was undone by {} {}{}; it was rebased onto change {} without what it did: propose it again to clear this",
        &undone.operation_id[..undone.operation_id.len().min(12)],
        undone.actor.as_deref().unwrap_or("someone"),
        undone
            .agent
            .as_deref()
            .or(undone.remote_token_name.as_deref())
            .unwrap_or(""),
        if undone.conflicted {
            " (it no longer applies)"
        } else {
            ""
        },
        undone.below_change_id_reverse_hex,
    )
}

impl TextRender for RepoStatus {
    #[expect(
        clippy::too_many_lines,
        reason = "one workspace's facts, in the order a reader needs them"
    )]
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        if let Some(ws) = &self.workspace_status {
            let id = ws.workspace.as_ref().map_or("-", |ws| ws.id.as_str());
            match &ws.working_copy {
                Some(change) => writeln!(w, "Workspace {id} on {}", change_line(change))?,
                None => writeln!(w, "Workspace {id}")?,
            }
            if let Some(undone) = ws
                .workspace
                .as_ref()
                .and_then(|ws| ws.undone_operation.as_deref())
            {
                writeln!(w, "{}", undone_line(undone))?;
            }
            for parent in &ws.parents {
                writeln!(w, "Parent {}", change_line(parent))?;
            }
            if ws.changed_file_count == 0 {
                writeln!(w, "Changed files: none")?;
            } else {
                writeln!(w, "Changed files ({}):", ws.changed_file_count)?;
                for file in &ws.changed_files {
                    writeln!(w, "{}", file_change_line(file))?;
                }
                let more = (ws.changed_file_count as usize).saturating_sub(ws.changed_files.len());
                if more > 0 {
                    writeln!(w, "... and {more} more")?;
                }
            }
            if ws.conflicted_path_count > 0 {
                writeln!(w, "Conflicted paths ({}):", ws.conflicted_path_count)?;
                for path in &ws.conflicted_paths {
                    writeln!(w, "{}", super::conflict::clean(path))?;
                }
                writeln!(
                    w,
                    "Each side, where it came from and who wrote it: reef conflict show"
                )?;
            }
            // R3.28: a conflict that waits for a person is not the agent's
            // to resolve.
            let blocked = u32::try_from(
                ws.conflict_assignments
                    .iter()
                    .filter(|row| row.state.as_deref() == Some("blocked"))
                    .count(),
            )
            .unwrap_or(u32::MAX);
            let to_resolve = ws.conflict_assignment_count.saturating_sub(blocked);
            let plural = |n: u32| if n == 1 { "" } else { "s" };
            if to_resolve > 0 {
                writeln!(
                    w,
                    "Assigned to you: {to_resolve} conflict{} to resolve: reef conflict assignments --mine",
                    plural(to_resolve)
                )?;
            }
            if blocked > 0 {
                writeln!(
                    w,
                    "Waiting for a person: {blocked} conflict{} (policy tier `ask`, or out of attempts); do not resolve: reef conflict assignments --mine --state blocked",
                    plural(blocked)
                )?;
            }
            if let Some(workspace) = &ws.workspace {
                for line in
                    super::render::overlap_lines(&workspace.overlaps, workspace.overlap_count)
                {
                    writeln!(w, "{line}")?;
                }
                // #424: who moved its change, and who is built on it.
                if let Some(moved) = &workspace.base_move {
                    writeln!(w, "Base moved: {}", super::render::base_moved_text(moved))?;
                }
                for line in super::render::built_on_lines(
                    &workspace.workspaces_above,
                    workspace.workspaces_above_count,
                ) {
                    writeln!(w, "Built on by: {line}")?;
                }
            }
        }
        if let Some(repo) = &self.repository {
            writeln!(w, "Repository {} at {}", repo.id, repo.root)?;
        }
        if let Some(repo) = &self.repository_status {
            match &repo.trunk {
                Some(trunk) => writeln!(
                    w,
                    "Trunk {} {} {}",
                    repo.trunk_bookmark.as_deref().unwrap_or("-"),
                    short(&trunk.change_id_reverse_hex),
                    short(&trunk.commit_id)
                )?,
                None => writeln!(w, "Trunk none")?,
            }
            writeln!(w, "Workspaces: {} active", repo.active_workspace_count)?;
            writeln!(w, "Heads: {}", repo.head_count)?;
            for (label, ids) in [
                ("Conflicted changes", &repo.conflicted_change_ids),
                ("Divergent changes", &repo.divergent_change_ids),
            ] {
                if !ids.is_empty() {
                    let ids: Vec<String> = ids
                        .iter()
                        .map(|id| short(&reef_client::json::reverse_hex(id)))
                        .collect();
                    writeln!(w, "{label}: {}", ids.join(" "))?;
                }
            }
        }
        let last_snapshot = self
            .workspace_status
            .as_ref()
            .is_some_and(|ws| ws.source.as_deref() == Some("last-snapshot"));
        if last_snapshot {
            writeln!(w, "(as of the last snapshot; edits since may be missing)")?;
        }
        Ok(())
    }
}

/// `reef log`: the entries, and the scope's workspace for the `@` mark.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub(crate) struct LogLines {
    pub(crate) entries: Vec<LogEntry>,
    #[serde(skip)]
    pub(crate) workspace: String,
}

impl TextRender for LogLines {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        for entry in &self.entries {
            writeln!(w, "{}", log_line(entry, &self.workspace))?;
        }
        Ok(())
    }
}

impl TextRender for ChangeSummary {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let change = &self.change;
        let signature = |signature: &Option<reef_client::json::Signature>| {
            signature.as_ref().map_or_else(
                || "-".to_owned(),
                |s| {
                    format!(
                        "{} <{}> {}",
                        s.name,
                        s.email,
                        s.at.as_deref().unwrap_or("-")
                    )
                },
            )
        };
        let parents: Vec<String> = change
            .parent_commit_ids
            .iter()
            .map(|id| short(id))
            .collect();
        let mut pairs = vec![
            ("change", change.change_id_reverse_hex.clone()),
            ("commit", change.commit_id.clone()),
            ("author", signature(&change.author)),
            ("committer", signature(&change.committer)),
        ];
        if !change.bookmarks.is_empty() {
            pairs.push(("bookmarks", change.bookmarks.join(" ")));
        }
        if let Some(lifecycle) = change.lifecycle.as_ref().filter(|l| l.recorded) {
            pairs.push(("state", super::proposal::lifecycle_words(lifecycle)));
        }
        pairs.push(("parents", parents.join(" ")));
        block(w, &pairs)?;
        writeln!(w)?;
        if change.description.trim().is_empty() {
            writeln!(w, "    (no description)")?;
        } else {
            for line in change.description.lines() {
                writeln!(w, "    {line}")?;
            }
        }
        writeln!(w)?;
        for file in &self.files {
            writeln!(w, "{}", file_change_line(file))?;
        }
        Ok(())
    }
}

/// `reef diff`: the diff, and the format asked for, which decides its
/// text.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub(crate) struct DiffText {
    pub(crate) diff: Diff,
    #[serde(skip)]
    pub(crate) format: DiffFormat,
    /// `--symbols`: each file's symbol changes instead of its lines.
    #[serde(skip)]
    pub(crate) symbols: bool,
    /// `--tests`: the diff's test changes instead of its files.
    #[serde(skip)]
    pub(crate) tests: bool,
    /// The revision `--test-policy` named, or `trunk()`.
    #[serde(skip)]
    pub(crate) policy_revision: String,
    /// The request named the operation read at (`--at-op`, `--at`), so the
    /// text names it first. A diff carries no operation time, and `git
    /// apply` skips the line.
    #[serde(skip)]
    pub(crate) named: bool,
}

impl TextRender for DiffText {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        if self.named && !self.diff.at_operation.is_empty() {
            at_operation_line(w, &self.diff.at_operation, None)?;
        }
        if self.tests {
            return test_changes(w, &self.diff, &self.policy_revision);
        }
        if self.symbols {
            return symbol_diff(w, &self.diff, self.format == DiffFormat::Stat);
        }
        match self.format {
            DiffFormat::Summary => {
                for file in &self.diff.files {
                    writeln!(w, "{}", file_change_line(&file.change))?;
                }
            }
            DiffFormat::Stat => {
                let (mut added, mut removed) = (0_u64, 0_u64);
                for file in &self.diff.files {
                    added += u64::from(file.lines_added);
                    removed += u64::from(file.lines_removed);
                    writeln!(
                        w,
                        "{} | +{} -{}",
                        file.change.path, file.lines_added, file.lines_removed
                    )?;
                }
                writeln!(
                    w,
                    "{} file{} changed, +{added} -{removed}",
                    self.diff.total_files,
                    if self.diff.total_files == 1 { "" } else { "s" }
                )?;
            }
            DiffFormat::Hunks | DiffFormat::Unspecified => {
                for file in &self.diff.files {
                    file_diff(w, file)?;
                }
            }
        }
        Ok(())
    }
}

/// `reef diff --tests`: each test file, its removed assertions and added
/// skips, then the totals and the policy that named test paths (R3.23).
fn test_changes(w: &mut dyn Write, diff: &Diff, revision: &str) -> io::Result<()> {
    let Some(tests) = &diff.tests else {
        return writeln!(w, "no test changes were read");
    };
    if tests.diff_too_large {
        return writeln!(
            w,
            "more than 1,000 files differ; name paths to narrow the diff"
        );
    }
    for file in &tests.files {
        test_file(w, file)?;
    }
    writeln!(w, "{}", test_summary(tests))?;
    writeln!(w, "{}", test_policy_words(tests, revision))
}

/// One test file's line, then its listed removed assertions and skips.
fn test_file(w: &mut dyn Write, file: &reef_client::json::TestFileChange) -> io::Result<()> {
    let mut line = format!("{:<8}  {}", test_kind_words(file), file.path);
    let counts = match (file.lines_added, file.lines_removed) {
        (0, 0) => String::new(),
        (added, 0) => format!("  +{added}"),
        (0, removed) => format!("  -{removed}"),
        (added, removed) => format!("  +{added} -{removed}"),
    };
    line.push_str(&counts);
    match file.source.as_deref() {
        Some("convention") => {
            let pattern = file.pattern.as_deref().unwrap_or("");
            let _ = write!(line, "  convention {pattern}");
        }
        Some("policy") => {
            let name = file.pattern.as_deref().unwrap_or("");
            let _ = write!(line, "  policy {name}");
        }
        _ => {}
    }
    if let Some(why) = test_scan_words(file.scan.as_deref()) {
        let _ = write!(line, "  {why}");
    }
    if file.moved_out {
        line.push_str("  moved out of the test paths");
    }
    writeln!(w, "{line}")?;
    // A removed assertion's line is the old side's, and so is the path of a
    // rename or copy; an added skip's line is the new side's.
    let from = matches!(file.kind.as_deref(), Some("renamed" | "copied"));
    let removed_path = match (from, file.old_path.as_deref()) {
        (true, Some(old)) => old,
        _ => &file.path,
    };
    for assertion in &file.removed_assertions {
        writeln!(
            w,
            "  {:<17}  {}:{}  {}{}",
            "removed assertion",
            removed_path,
            assertion.line,
            assertion.text,
            if assertion.cut { "…" } else { "" }
        )?;
    }
    for skip in &file.skips {
        writeln!(
            w,
            "  {:<17}  {}:{}  {}{}",
            test_line_words(skip.kind.as_deref()),
            file.path,
            skip.line,
            skip.text,
            if skip.cut { "…" } else { "" }
        )?;
    }
    Ok(())
}

/// The report's totals, and what was not read, by pattern.
fn test_summary(tests: &reef_client::json::TestChanges) -> String {
    let mut counts = Vec::new();
    for (count, word) in [
        (tests.added, "added"),
        (tests.modified, "modified"),
        (tests.deleted, "deleted"),
        (tests.renamed, "renamed"),
        (tests.inline, "inline"),
    ] {
        if count > 0 {
            counts.push(format!("{count} {word}"));
        }
    }
    let counts = if counts.is_empty() {
        "no test file changed".to_owned()
    } else {
        counts.join(", ")
    };
    let mut summary = if tests.files_total == 0 {
        "no test file or inline test changed".to_owned()
    } else {
        format!("{} ({})", plural_of(tests.files_total, "test file"), counts)
    };
    let removed = match tests.assertions_removed {
        0 => "no assertion removed".to_owned(),
        1 => "1 assertion removed".to_owned(),
        n => format!("{n} assertions removed"),
    };
    let _ = write!(summary, ": {removed}");
    if tests.assertions_added == 1 {
        summary.push_str(", 1 added");
    } else if tests.assertions_added > 1 {
        let _ = write!(summary, ", {} added", tests.assertions_added);
    }
    if tests.skips_added == 1 {
        summary.push_str(", 1 skip added");
    } else if tests.skips_added > 1 {
        let _ = write!(summary, ", {} skips added", tests.skips_added);
    }
    summary.push_str(", by pattern");
    if tests.not_scanned > 0 {
        let _ = write!(summary, "; {} not read", tests.not_scanned);
    }
    if tests.inline_unread > 0 {
        let _ = write!(
            summary,
            "; {} not read for inline tests",
            plural_of(tests.inline_unread, "Rust file")
        );
    }
    summary
}

/// The policy that named test paths, and whether it loaded.
fn test_policy_words(tests: &reef_client::json::TestChanges, revision: &str) -> String {
    let Some(policy) = tests.policy.as_ref() else {
        return "test paths: conventions".to_owned();
    };
    let short = policy
        .commit_id
        .get(..8)
        .unwrap_or(policy.commit_id.as_str());
    let mut line = "test paths: conventions".to_owned();
    match policy.state.as_deref() {
        Some("loaded") => {
            let _ = write!(
                line,
                " and the policy's {} at {short}",
                policy.entries.join(", ")
            );
        }
        Some("no_policy") => {
            let _ = write!(line, "; {revision} {short} has no reef-policy.toml");
        }
        Some("no_entries") => {
            let _ = write!(line, "; {revision} {short}'s policy names no test paths");
        }
        Some("invalid") => {
            let _ = write!(line, "; {revision} {short}'s policy does not load");
        }
        _ => {}
    }
    line
}

fn test_kind_words(file: &reef_client::json::TestFileChange) -> String {
    if file.source.as_deref() == Some("inline") {
        return "inline".to_owned();
    }
    let from = file.old_path.as_deref().unwrap_or("");
    match file.kind.as_deref() {
        Some("added") => "added".to_owned(),
        Some("deleted") => "deleted".to_owned(),
        Some("renamed") => format!("renamed from {from}"),
        Some("copied") => format!("copied from {from}"),
        _ => "modified".to_owned(),
    }
}

fn test_scan_words(scan: Option<&str>) -> Option<&'static str> {
    match scan {
        Some("too_large") => Some("not read: over 1 MiB"),
        Some("binary") => Some("not read: binary"),
        Some("not_a_file") => Some("not read: not a file"),
        Some("cut") => Some("not read: read limit reached"),
        Some("no_rules") => Some("no assertion patterns for this language"),
        _ => None,
    }
}

fn test_line_words(kind: Option<&str>) -> &'static str {
    match kind {
        Some("only") => "focus added",
        _ => "skip added",
    }
}

fn plural_of(count: u32, one: &str) -> String {
    if count == 1 {
        format!("{count} {one}")
    } else {
        format!("{count} {one}s")
    }
}

/// `reef diff --symbols`: each file's summary line, then its symbol
/// changes, nested under their enclosing ones, then the totals (R2.15).
fn symbol_diff(w: &mut dyn Write, diff: &Diff, stat: bool) -> io::Result<()> {
    for file in &diff.files {
        let mut line = file_change_line(&file.change);
        if stat {
            let _ = write!(line, " | +{} -{}", file.lines_added, file.lines_removed);
        }
        let Some(symbols) = &file.symbols else {
            writeln!(w, "{line}")?;
            continue;
        };
        match symbols.coverage.as_deref() {
            Some("covered") | None => writeln!(w, "{line}")?,
            Some("skipped") => {
                let why = symbols
                    .skip_reason
                    .as_deref()
                    .map_or(String::new(), |r| format!(", {}", r.replace('_', " ")));
                writeln!(w, "{line}  (no symbols: skipped{why})")?;
            }
            Some(other) => writeln!(w, "{line}  (no symbols: {})", other.replace('_', " "))?,
        }
        // Each change under the listed change that encloses it, so a
        // removed method sits under its class, not under whatever was
        // printed before it.
        let changes = &symbols.changes;
        let parent = |c: &reef_client::json::SymbolChange| {
            c.enclosing_symbol.as_deref().and_then(|e| {
                changes
                    .iter()
                    .position(|p| p.symbol == e && !std::ptr::eq(p, c))
            })
        };
        let parents: Vec<Option<usize>> = changes.iter().map(parent).collect();
        let mut stack: Vec<(usize, usize)> = (0..changes.len())
            .rev()
            .filter(|&i| parents[i].is_none())
            .map(|i| (i, 0))
            .collect();
        let mut printed = vec![false; changes.len()];
        let mut seeds = 0..changes.len();
        // Anything a cycle of enclosing symbols kept out goes at the top.
        let mut next = |stack: &mut Vec<(usize, usize)>, printed: &[bool]| {
            stack
                .pop()
                .or_else(|| seeds.by_ref().find(|&i| !printed[i]).map(|i| (i, 0)))
        };
        while let Some((i, level)) = next(&mut stack, &printed) {
            if std::mem::replace(&mut printed[i], true) {
                continue;
            }
            let change = &changes[i];
            let indent = "  ".repeat(level + 1);
            writeln!(w, "{indent}{}", symbol_change_line(file, change))?;
            if let Some(sites) = call_site_line(change) {
                writeln!(w, "{indent}    {sites}")?;
            }
            stack.extend(
                (0..changes.len())
                    .rev()
                    .filter(|&j| parents[j] == Some(i))
                    .map(|j| (j, level + 1)),
            );
        }
        if symbols.truncated {
            writeln!(w, "  (more symbol changes than are listed)")?;
        }
    }
    let total = diff.total_files;
    let mut line = format!("{total} file{} changed", if total == 1 { "" } else { "s" });
    if let Some(summary) = &diff.symbol_summary {
        let counts: Vec<String> = [
            (summary.changed, "changed"),
            (summary.added, "added"),
            (summary.removed, "removed"),
            (summary.moved, "moved"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {what}"))
        .collect();
        line.push_str("; symbols: ");
        line.push_str(&if counts.is_empty() {
            "none".to_owned()
        } else {
            counts.join(", ")
        });
    }
    writeln!(w, "{line}")
}

/// `~ method Parser#parse()  +8 -2`: a mark, the kind, the short symbol, and
/// the lines or where it moved from.
fn symbol_change_line(file: &FileDiff, change: &reef_client::json::SymbolChange) -> String {
    let kind = change.kind.as_deref().unwrap_or("");
    let mark = match kind {
        "added" => '+',
        "removed" => '-',
        "moved" => '>',
        _ => '~',
    };
    // A removed symbol spells its old file.
    let path = match kind {
        "removed" => change
            .old_path
            .as_deref()
            .or(file.change.old_path.as_deref())
            .unwrap_or(&file.change.path),
        _ => &file.change.path,
    };
    let short = reef_client::symbol_text::short_symbol(&change.symbol, path);
    let mut line = match &change.symbol_kind {
        Some(what) => format!("{mark} {what} {short}"),
        None => format!("{mark} {short}"),
    };
    match kind {
        "moved" => {
            // A move into a copied file comes from the copy's source.
            let from = change
                .old_path
                .as_deref()
                .or(file.change.old_path.as_deref());
            if let Some(from) = from {
                let _ = write!(line, "  moved from {from}");
            }
        }
        "added" => {
            let _ = write!(line, "  +{}", change.lines_added);
        }
        "removed" => {
            let _ = write!(line, "  -{}", change.lines_removed);
        }
        _ => {
            let _ = write!(line, "  +{} -{}", change.lines_added, change.lines_removed);
            if change.nested_only {
                line.push_str(", in members");
            }
        }
    }
    line
}

/// The line under a change about its call sites, if any.
fn call_site_line(change: &reef_client::json::SymbolChange) -> Option<String> {
    match change.call_site_status.as_deref()? {
        "not_tracked" => Some(format!(
            "call sites not tracked by tags for {}s",
            change.symbol_kind.as_deref().unwrap_or("symbol")
        )),
        "index_incomplete" => Some("call sites pending: the index is being built".to_owned()),
        "page_limit" => Some("call sites not looked up: page limit".to_owned()),
        status => {
            let count = change.call_site_count;
            if count == 0 && status == "capped" {
                return Some(format!(
                    "call sites not counted: over 10,000 candidates; reef symbols list --name {} lists them",
                    change.name
                ));
            }
            if count == 0 {
                return None;
            }
            let shown: Vec<String> = change
                .call_sites
                .iter()
                .take(3)
                .map(|site| {
                    let line = site.range.map_or(0, |r| r[0] + 1);
                    match &site.caller {
                        Some(caller) => format!(
                            "{}:{line} in {}",
                            site.path,
                            reef_client::symbol_text::short_symbol(caller, &site.path)
                        ),
                        None => format!("{}:{line}", site.path),
                    }
                })
                .collect();
            let shown_count = u32::try_from(shown.len()).unwrap_or(u32::MAX);
            let mut text = format!(
                "{}{count} call site{}: {}",
                if status == "capped" { "at least " } else { "" },
                if count == 1 { "" } else { "s" },
                shown.join(", ")
            );
            if count > shown_count {
                let _ = write!(text, ", and {} more", count - shown_count);
            }
            let exact = change
                .call_sites
                .iter()
                .all(|s| s.source.as_deref() == Some("scip"));
            if exact && !change.call_sites.is_empty() {
                text.push_str(" (exact)");
            } else {
                match change.name_definitions {
                    0 if change.kind.as_deref() == Some("removed") => {
                        text.push_str(" (by name, no definition remains)");
                    }
                    0 | 1 => text.push_str(" (by name)"),
                    n => {
                        let _ = write!(text, " (by name, {n} definitions)");
                    }
                }
            }
            Some(text)
        }
    }
}

/// One file, git-style; for reading, not promised to `git apply`.
fn file_diff(w: &mut dyn Write, file: &FileDiff) -> io::Result<()> {
    let change = &file.change;
    let new = &change.path;
    let old = change.old_path.as_deref().unwrap_or(new);
    writeln!(w, "diff --git a/{old} b/{new}")?;
    match change.kind.as_deref() {
        Some("renamed") => writeln!(w, "rename from {old}\nrename to {new}")?,
        Some("copied") => writeln!(w, "copy from {old}\ncopy to {new}")?,
        _ => {}
    }
    if file.binary {
        return writeln!(w, "Binary files differ");
    }
    if file.too_large {
        return writeln!(w, "File too large to diff (over 16 MiB)");
    }
    if change.kind.as_deref() == Some("added") {
        writeln!(w, "--- /dev/null")?;
    } else {
        writeln!(w, "--- a/{old}")?;
    }
    if change.kind.as_deref() == Some("deleted") {
        writeln!(w, "+++ /dev/null")?;
    } else {
        writeln!(w, "+++ b/{new}")?;
    }
    if file.conflict {
        writeln!(w, "(conflict)")?;
    }
    for hunk in &file.hunks {
        writeln!(
            w,
            "@@ -{},{} +{},{} @@",
            hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines
        )?;
        w.write_all(hunk.lines.as_bytes())?;
    }
    if !file.hunks.is_empty() && (file.old_no_final_newline || file.new_no_final_newline) {
        writeln!(w, "\\ No newline at end of file")?;
    }
    if file.truncated {
        writeln!(w, "(diff truncated)")?;
    }
    Ok(())
}

/// `<op> <ended_at> <kind>[/<snapshot kind>] <workspace or -> <agent or
/// -> <first description line>`.
fn op_line(op: &Operation) -> String {
    let mut kind = op.kind.clone().unwrap_or_else(|| "-".to_owned());
    if let Some(snapshot) = &op.snapshot_kind {
        kind.push('/');
        kind.push_str(snapshot);
    }
    // A lifecycle transition (R3.09): `transition/proposed`.
    if let Some(to) = op.transitions.first().and_then(|t| t.to.as_deref()) {
        kind.push('/');
        kind.push_str(to);
    }
    format!(
        "{} {} {kind} {} {} {}",
        short(&op.id),
        op.ended_at.as_deref().unwrap_or("-"),
        op.workspace_id.as_deref().unwrap_or("-"),
        op.agent.as_deref().unwrap_or("-"),
        op.description.lines().next().unwrap_or_default()
    )
}

/// `reef op log`.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub(crate) struct OpLines(pub(crate) Vec<Operation>);

impl TextRender for OpLines {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        for op in &self.0 {
            writeln!(w, "{}", op_line(op))?;
        }
        Ok(())
    }
}

/// One operation of `reef op watch`: `op log`'s line, or the object
/// `op show` prints as one JSON line.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub(crate) struct OpLine(pub(crate) Operation);

impl TextRender for OpLine {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        writeln!(w, "{}", op_line(&self.0))
    }
}

/// One event of `reef presence watch` (R2.10): one line of text, or the
/// event as one JSON line.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub(crate) struct PresenceLine(pub(crate) PresenceEvent);

impl TextRender for PresenceLine {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let event = &self.0;
        let presence = &event.presence;
        // Workspace ids are 16 hex; 8 tell them apart in a fleet.
        let workspace = presence
            .workspace_id
            .as_deref()
            .map_or("-", |id| id.get(..8).unwrap_or(id));
        let says = if event.ended {
            match &event.end_reason {
                Some(reason) => format!("ended ({reason})"),
                None => "ended".to_owned(),
            }
        } else {
            presence_says(presence)
        };
        writeln!(w, "{} {} {workspace} {says}", presence.kind, presence.agent)
    }
}

/// A reported presence entry (R2.11): the entry in JSON, its id alone in
/// text, so `id=$(reef presence report -o text ...)` works.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub(crate) struct Reported(pub(crate) Presence);

impl TextRender for Reported {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        writeln!(w, "{}", self.0.id)
    }
}

/// What a live presence entry says, in a few words.
fn presence_says(presence: &Presence) -> String {
    if let Some(activity) = &presence.activity {
        return activity.clone();
    }
    if !presence.paths.is_empty() {
        let mut shown: Vec<&str> = presence.paths.iter().take(3).map(String::as_str).collect();
        let more = presence.paths.len().saturating_sub(3);
        let more = (more > 0).then(|| format!("(+{more})"));
        shown.extend(more.as_deref());
        return shown.join(" ");
    }
    if let Some(progress) = &presence.progress {
        let total = progress
            .total
            .map_or_else(String::new, |total| format!("/{total}"));
        return format!(
            "{} {}{total} {}",
            progress.phase.as_deref().unwrap_or("-"),
            progress.done,
            progress.unit.as_deref().unwrap_or_default()
        )
        .trim_end()
        .to_owned();
    }
    if let Some(lease) = &presence.lease {
        return format!("lease until {}", lease.expires_at.as_deref().unwrap_or("-"));
    }
    String::new()
}

/// `reef op show`.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub(crate) struct OpShow(pub(crate) Operation);

impl TextRender for OpShow {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let op = &self.0;
        let or_dash = |value: Option<&str>| value.unwrap_or("-").to_owned();
        let mut kind = or_dash(op.kind.as_deref());
        if let Some(snapshot) = &op.snapshot_kind {
            kind.push('/');
            kind.push_str(snapshot);
        }
        let parents: Vec<String> = op.parent_ids.iter().map(|id| short(id)).collect();
        block(
            w,
            &[
                ("operation", op.id.clone()),
                ("ended", or_dash(op.ended_at.as_deref())),
                ("kind", kind),
                ("workspace", or_dash(op.workspace_id.as_deref())),
                ("agent", or_dash(op.agent.as_deref())),
                ("user", format!("{}@{}", op.username, op.hostname)),
                ("parents", parents.join(" ")),
                ("description", first_line(&op.description).to_owned()),
            ],
        )?;
        let Some(effects) = &op.effects else {
            return Ok(());
        };
        let id = |id: &Option<String>| id.as_deref().map_or_else(|| "-".to_owned(), short);
        for change in &effects.changes {
            let rh = short(&change.change_id_reverse_hex);
            match change.kind.as_deref() {
                Some("rewritten") => writeln!(
                    w,
                    "rewritten {rh} {} -> {}",
                    id(&change.previous_commit_id),
                    id(&change.commit_id)
                )?,
                Some("abandoned" | "hidden") => writeln!(
                    w,
                    "{} {rh} {}",
                    change.kind.as_deref().unwrap_or_default(),
                    id(&change.previous_commit_id)
                )?,
                kind => writeln!(
                    w,
                    "{} {rh} {}",
                    kind.unwrap_or("changed"),
                    id(&change.commit_id)
                )?,
            }
        }
        for bookmark in &effects.bookmarks {
            let name = match &bookmark.remote {
                Some(remote) => format!("{}@{remote}", bookmark.name),
                None => bookmark.name.clone(),
            };
            writeln!(w, "bookmark {name} -> {}", id(&bookmark.commit_id))?;
        }
        for wc in &effects.working_copies {
            let ws = wc.workspace_id.as_deref().unwrap_or(&wc.jj_workspace);
            writeln!(w, "working copy {ws} -> {}", id(&wc.commit_id))?;
        }
        Ok(())
    }
}

/// `reef file list`: one path per line, directories ending in `/`.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub(crate) struct FileLines(pub(crate) Vec<FileEntry>);

impl TextRender for FileLines {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        for entry in &self.0 {
            let slash = if entry.kind.as_deref() == Some("directory") {
                "/"
            } else {
                ""
            };
            writeln!(w, "{}{slash}", entry.path)?;
        }
        Ok(())
    }
}

impl TextRender for FileRead {
    /// Only for the trait: `file read` writes the bytes itself in text
    /// mode.
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        w.write_all(self.content.as_deref().unwrap_or_default().as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use reef_api::v1;

    use super::*;

    fn render(value: &dyn TextRender) -> String {
        let mut buffer = Vec::new();
        value.render(&mut buffer).unwrap();
        String::from_utf8(buffer).unwrap()
    }

    #[test]
    fn diffs_print_git_style() {
        let diff = v1::GetDiffResponse {
            total_files: 2,
            files: vec![
                v1::FileDiff {
                    change: Some(v1::FileChange {
                        path: "a".into(),
                        kind: v1::FileChangeKind::Modified.into(),
                        ..v1::FileChange::default()
                    }),
                    lines_added: 1,
                    hunks: vec![v1::Hunk {
                        old_start: 1,
                        old_lines: 1,
                        new_start: 1,
                        new_lines: 2,
                        lines: " one\n+two\n".into(),
                    }],
                    new_no_final_newline: true,
                    ..v1::FileDiff::default()
                },
                v1::FileDiff {
                    change: Some(v1::FileChange {
                        path: "new".into(),
                        old_path: "old".into(),
                        kind: v1::FileChangeKind::Renamed.into(),
                        ..v1::FileChange::default()
                    }),
                    ..v1::FileDiff::default()
                },
            ],
            ..v1::GetDiffResponse::default()
        };
        let text = |format| {
            render(&DiffText {
                diff: Diff::from(&diff),
                format,
                symbols: false,
                tests: false,
                policy_revision: "trunk()".to_owned(),
                named: false,
            })
        };
        assert_eq!(
            text(DiffFormat::Hunks),
            "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1,1 +1,2 @@\n one\n+two\n\\ No newline at end of file\n\
             diff --git a/old b/new\nrename from old\nrename to new\n--- a/old\n+++ b/new\n"
        );
        assert_eq!(text(DiffFormat::Summary), "M a\nR old -> new\n");
        assert_eq!(
            text(DiffFormat::Stat),
            "a | +1 -0\nnew | +0 -0\n2 files changed, +1 -0\n"
        );
    }

    // #126 test 5a
    #[test]
    fn status_text_names_a_named_operation() {
        let id = "9e".repeat(64);
        let response = v1::GetStatusResponse {
            at_operation: id.clone(),
            repository_status: Some(v1::RepositoryStatus {
                active_workspace_count: 1,
                head_count: 2,
                last_operation: Some(v1::Operation {
                    id: id.clone(),
                    ended_at: Some(prost_types::Timestamp {
                        seconds: 1_762_191_474,
                        nanos: 807_000_000,
                    }),
                    ..v1::Operation::default()
                }),
                ..v1::RepositoryStatus::default()
            }),
            ..v1::GetStatusResponse::default()
        };
        let text = |response: &v1::GetStatusResponse, named| {
            render(&StatusText {
                status: RepoStatus::from(response),
                named,
            })
        };
        let head = text(&response, false);
        assert!(!head.contains("At operation"), "{head}");
        assert_eq!(
            text(&response, true),
            format!("At operation 9e9e9e9e9e9e (2025-11-03T17:37:54.807Z)\n{head}")
        );
        let mut untimed = response.clone();
        if let Some(op) = untimed
            .repository_status
            .as_mut()
            .and_then(|repo| repo.last_operation.as_mut())
        {
            op.ended_at = None;
        }
        assert_eq!(
            text(&untimed, true),
            format!("At operation 9e9e9e9e9e9e\n{}", text(&untimed, false))
        );
    }

    // #126 test 5b
    #[test]
    fn diff_text_names_a_named_operation() {
        let diff = v1::GetDiffResponse {
            at_operation: "9e".repeat(64),
            total_files: 1,
            files: vec![v1::FileDiff {
                change: Some(v1::FileChange {
                    path: "a".into(),
                    kind: v1::FileChangeKind::Modified.into(),
                    ..v1::FileChange::default()
                }),
                ..v1::FileDiff::default()
            }],
            ..v1::GetDiffResponse::default()
        };
        let text = |format, symbols, named| {
            render(&DiffText {
                diff: Diff::from(&diff),
                format,
                symbols,
                tests: false,
                policy_revision: "trunk()".to_owned(),
                named,
            })
        };
        for (format, symbols) in [
            (DiffFormat::Summary, false),
            (DiffFormat::Stat, false),
            (DiffFormat::Hunks, false),
            (DiffFormat::Summary, true),
        ] {
            let head = text(format, symbols, false);
            assert!(!head.contains("At operation"), "{head}");
            assert_eq!(
                text(format, symbols, true),
                format!("At operation 9e9e9e9e9e9e\n{head}")
            );
        }
    }

    // Low 5 of the review: a rename's removed assertion prints the old path,
    // where its line is; a skip added prints the new path.
    #[test]
    fn test_changes_label_a_renames_old_side() {
        let diff = v1::GetDiffResponse {
            total_files: 1,
            files: vec![v1::FileDiff {
                change: Some(v1::FileChange {
                    path: "src/old.rs".into(),
                    kind: v1::FileChangeKind::Renamed.into(),
                    old_path: "tests/old.rs".into(),
                    ..v1::FileChange::default()
                }),
                ..v1::FileDiff::default()
            }],
            tests: Some(v1::TestChanges {
                files_total: 1,
                renamed: 1,
                assertions_removed: 1,
                skips_added: 1,
                files: vec![v1::TestFileChange {
                    path: "src/old.rs".into(),
                    kind: v1::FileChangeKind::Renamed.into(),
                    old_path: "tests/old.rs".into(),
                    source: v1::TestPathSource::Convention.into(),
                    pattern: "**/tests/**".into(),
                    scan: v1::TestScan::Scanned.into(),
                    removed_assertions: vec![v1::TestLine {
                        line: 5,
                        text: "assert!(x);".into(),
                        kind: v1::TestLineKind::Assertion.into(),
                        ..v1::TestLine::default()
                    }],
                    skips: vec![v1::TestLine {
                        line: 9,
                        text: "#[ignore]".into(),
                        kind: v1::TestLineKind::Skip.into(),
                        ..v1::TestLine::default()
                    }],
                    ..v1::TestFileChange::default()
                }],
                ..v1::TestChanges::default()
            }),
            ..v1::GetDiffResponse::default()
        };
        let text = render(&DiffText {
            diff: Diff::from(&diff),
            format: DiffFormat::Summary,
            symbols: false,
            tests: true,
            policy_revision: "trunk()".to_owned(),
            named: false,
        });
        assert!(
            text.contains("  removed assertion  tests/old.rs:5  assert!(x);\n"),
            "{text}"
        );
        assert!(
            text.contains("  skip added         src/old.rs:9  #[ignore]\n"),
            "{text}"
        );
    }

    #[test]
    fn log_lines_mark_the_workspace_and_markers() {
        let entry = |workspace: &str, empty: bool| {
            LogEntry::from(&v1::LogEntry {
                change: Some(v1::Change {
                    change_id: "0123456789abcdef".into(),
                    commit_id: "c0ffee0000000000".into(),
                    description: "fix parser\n\nbody\n".into(),
                    empty,
                    bookmarks: vec!["main".into()],
                    workspace_ids: vec![workspace.into()],
                    ..v1::Change::default()
                }),
                edges: Vec::new(),
            })
        };
        let lines = LogLines {
            entries: vec![entry("ws1", false), entry("ws2", true)],
            workspace: "ws1".into(),
        };
        assert_eq!(
            render(&lines),
            "@ zyxwvutsrqpo c0ffee000000 main fix parser\n  zyxwvutsrqpo c0ffee000000 main empty fix parser\n"
        );
        let json = serde_json::to_value(&lines).unwrap();
        assert!(json.is_array(), "{json}");
    }

    #[test]
    fn file_lines_end_directories_in_a_slash() {
        let lines = FileLines(vec![
            FileEntry::from(&v1::FileEntry {
                path: "src".into(),
                r#type: v1::EntryType::Directory.into(),
                file_id: String::new(),
                git_mode: String::new(),
            }),
            FileEntry::from(&v1::FileEntry {
                path: "a.rs".into(),
                r#type: v1::EntryType::File.into(),
                file_id: "ff".into(),
                git_mode: String::new(),
            }),
        ]);
        assert_eq!(render(&lines), "src/\na.rs\n");
    }

    /// One landed change with the given activity agents and author.
    fn history(agents: &[Option<&str>], author: Option<&str>) -> HistoryText {
        HistoryText(History::from(&v1::QueryChangesResponse {
            changes: vec![v1::HistoryChange {
                change_id: "0123456789abcdef".into(),
                outcome: v1::ChangeOutcome::Landed.into(),
                subject: "fix parser".into(),
                author_email: author.unwrap_or_default().into(),
                activity: agents
                    .iter()
                    .map(|agent| v1::ChangeActivity {
                        agent: agent.unwrap_or_default().into(),
                        ..v1::ChangeActivity::default()
                    })
                    .collect(),
                matched_paths: vec!["src/parser.rs".into()],
                ..v1::HistoryChange::default()
            }],
            ..v1::QueryChangesResponse::default()
        }))
    }

    /// The who column of a one-change history.
    fn who(history: &HistoryText) -> String {
        let text = render(history);
        let line = text.lines().next().unwrap();
        line.strip_prefix("zyxwvutsrqpo  landed     ")
            .and_then(|rest| rest.strip_suffix(" -  fix parser"))
            .unwrap_or_else(|| panic!("{text}"))
            .to_owned()
    }

    #[test]
    fn history_text_names_the_author_without_an_agent() {
        let text = render(&history(&[None], Some("bot-2@agents.invalid")));
        assert_eq!(
            text,
            "zyxwvutsrqpo  landed     <bot-2@agents.invalid> -  fix parser\n    src/parser.rs\n1 change\n"
        );
        assert_eq!(
            render(&history(&[], Some("bot-2@agents.invalid"))),
            text,
            "no activity rows at all"
        );
    }

    #[test]
    fn history_text_lists_agents_not_the_author() {
        let agents = [Some("bot-4"), None, Some("bot-5"), Some("bot-4")];
        assert_eq!(
            who(&history(&agents, Some("bot-2@agents.invalid"))),
            "bot-4, bot-5  "
        );
    }

    #[test]
    fn history_text_caps_agents_and_skips_agentless_rows() {
        let agents = [
            Some("a"),
            None,
            Some("b"),
            Some("c"),
            None,
            Some("d"),
            Some("e"),
        ];
        assert_eq!(who(&history(&agents, None)), "a, b, c +2    ");
    }

    #[test]
    fn history_text_dash_without_agent_or_author() {
        assert_eq!(who(&history(&[None], None)), "-             ");
    }
}

/// `reef history` (R2.16): one line per change (its id, outcome, who wrote
/// it, last write and subject) with its matched touches and paths indented,
/// or one line per group; then the count and what the history covers. Who
/// wrote it is its agents, or its author's email in angle brackets when no
/// agent wrote it (#115).
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub(crate) struct HistoryText(pub(crate) History);

/// A change's who column: its first three named agents, newest first, then
/// ` +N`; else `<author email>` (no Reef agent wrote it: committed or
/// fetched outside Reef, or written by another jj client); else `-`. Rows
/// with no agent are such operations, not writers, so they never print
/// beside named agents (#115). It reads the rows the daemon sends, the
/// newest 16 (`activity_count` may be more).
fn history_who(change: &HistoryChange) -> String {
    let mut agents: Vec<&str> = Vec::new();
    for agent in change.activity.iter().filter_map(|a| a.agent.as_deref()) {
        if !agents.contains(&agent) {
            agents.push(agent);
        }
    }
    if agents.is_empty() {
        return change
            .author_email
            .as_deref()
            .map_or_else(|| "-".to_owned(), |email| format!("<{email}>"));
    }
    let mut who = agents[..agents.len().min(3)].join(", ");
    if agents.len() > 3 {
        let _ = write!(who, " +{}", agents.len() - 3);
    }
    who
}

fn touch_mark(change: Option<&str>) -> &'static str {
    match change {
        Some("added") => "+",
        Some("removed") => "-",
        Some("moved") => ">",
        _ => "~",
    }
}

impl TextRender for HistoryText {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        let history = &self.0;
        if !history.groups.is_empty() {
            for group in &history.groups {
                let mut keys = Vec::new();
                for key in [&group.agent, &group.workspace_id, &group.outcome]
                    .into_iter()
                    .flatten()
                {
                    keys.push(key.as_str());
                }
                if keys.is_empty() {
                    keys.push("-");
                }
                writeln!(w, "{}  {}", keys.join("  "), group.count)?;
            }
            if history.groups_truncated {
                writeln!(w, "(more groups not shown)")?;
            }
            return Ok(());
        }
        for change in &history.changes {
            let who = history_who(change);
            let mut outcome = change.outcome.clone().unwrap_or_else(|| "-".to_owned());
            for (set, flag) in [
                (change.divergent, "divergent"),
                (change.empty, "empty"),
                (change.touches_state.as_deref() == Some("stale"), "stale"),
            ] {
                if set {
                    outcome.push(' ');
                    outcome.push_str(flag);
                }
            }
            writeln!(
                w,
                "{}  {outcome:<10} {who:<14} {}  {}",
                change
                    .change_id_reverse_hex
                    .get(..ID_WIDTH)
                    .unwrap_or(&change.change_id_reverse_hex),
                change.last_at.as_deref().unwrap_or("-"),
                change.subject
            )?;
            for touch in &change.touches {
                writeln!(
                    w,
                    "    {} {} {}  {}",
                    touch_mark(touch.change.as_deref()),
                    touch.kind.as_deref().unwrap_or("symbol"),
                    reef_client::symbol_text::short_symbol(&touch.symbol, &touch.path),
                    touch.path
                )?;
            }
            for path in &change.matched_paths {
                writeln!(w, "    {path}")?;
            }
        }
        let coverage = &history.coverage;
        let mut tail = format!(
            "{} change{}",
            history.changes.len(),
            if history.changes.len() == 1 { "" } else { "s" }
        );
        let mut notes = Vec::new();
        if let Some(oldest) = &coverage.oldest_at {
            notes.push(format!(
                "history from {}",
                oldest.get(..10).unwrap_or(oldest)
            ));
        }
        if coverage.backfilling {
            notes.push("history is still being indexed".to_owned());
        }
        if coverage.pending > 0 {
            notes.push(format!("{} changes pending", coverage.pending));
        }
        if !notes.is_empty() {
            let _ = write!(tail, " ({})", notes.join("; "));
        }
        writeln!(w, "{tail}")
    }
}
