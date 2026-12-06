//! A diff's test changes (R3.23): the test files it adds, changes, renames
//! and deletes, Rust files' inline test regions, and the assertions, skips
//! and focuses their changed lines remove or add, by path and by line
//! pattern. Not a test run: an assertion behind a helper is not seen, and
//! every summary says the findings are by pattern.
//!
//! The report is one per request, over the whole diff, and the read is
//! bounded: at most 1 MiB a side and 16 MiB a request, test files first, so
//! a large Rust change spends its budget on tests before code.

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash as _, Hasher as _};

use reef_api::v1;
use reef_lib::jj::MergedTree;
use reef_lib::jj::diff::{self, ChangeKind, DiffPair};
use reef_lib::jj::files::{self, FileError, TreeFile};
use reef_policy::{LineKind, TestLanguage, TestPathReason, TestPaths, test_code};

/// Files the report lists (test files, then files with inline tests, in
/// path order); past it they are counted (R3.23).
pub const MAX_LISTED_FILES: usize = 200;
/// Removed assertions, and added skips, listed per file; past it counted.
pub const MAX_LISTED_LINES: usize = 20;
/// A side larger than this is not read: the file's scan is `TOO_LARGE`.
pub const MAX_SIDE_BYTES: u64 = 1 << 20;
/// Once this many bytes were read for one request, no further file is
/// read: its scan is `CUT`. A side over [`MAX_SIDE_BYTES`] is charged that
/// limit plus one, because the probe read that much before giving up, so
/// many oversized files cannot slip past the limit. A file started is read
/// whole, so a request reads at most this plus two sides.
pub const MAX_READ_BYTES: u64 = 16 << 20;
/// Characters of a line's text in the report; a longer one is cut.
pub const MAX_TEXT_CHARS: usize = 200;

/// The test report of a diff whose differing files are `pairs` (`None`:
/// more than `RENAME_LIMIT`), reading blobs through `tree`, with `paths`
/// and `policy` from the request's policy revision. `stop` is checked
/// between files.
pub(crate) async fn report(
    tree: &MergedTree,
    pairs: Option<&[DiffPair]>,
    paths: &TestPaths,
    policy: v1::TestPolicy,
    stop: &dyn Fn() -> bool,
) -> Result<v1::TestChanges, FileError> {
    let Some(pairs) = pairs else {
        return Ok(v1::TestChanges {
            diff_too_large: true,
            policy: Some(policy),
            ..v1::TestChanges::default()
        });
    };
    let (test_files, inline) = classify(pairs, paths);
    let mut read = 0_u64;
    let mut inline_unread = 0_u32;
    let mut found = Vec::with_capacity(test_files.len() + inline.len());
    for (candidate, is_inline) in test_files
        .into_iter()
        .map(|candidate| (candidate, false))
        .chain(inline.into_iter().map(|candidate| (candidate, true)))
    {
        if stop() {
            break;
        }
        if read >= MAX_READ_BYTES {
            if is_inline {
                inline_unread = inline_unread.saturating_add(1);
            } else {
                let language = language_of(&candidate);
                found.push(listed(candidate, Scan::Cut, language));
            }
            continue;
        }
        let Some(language) = language_of(&candidate) else {
            found.push(listed(candidate, Scan::NoRules, None));
            continue;
        };
        let sides = match sides(tree, &candidate, &mut read).await? {
            Ok(sides) => sides,
            Err(scan) => {
                // An inline candidate that could not be read is listed when
                // the reason is one a person must see: a file replaced by a
                // symlink, or grown past the side limit, may have lost its
                // tests, and dropping it would read as an all-clear. A binary
                // candidate is dropped, as the brief says.
                if !is_inline || matches!(scan, Scan::TooLarge | Scan::NotAFile) {
                    found.push(listed(candidate, scan, Some(language)));
                }
                continue;
            }
        };
        let Some(scanned) = scan(language, &sides.0, &sides.1, is_inline) else {
            // An inline candidate whose regions do not differ: not listed.
            continue;
        };
        found.push(Scanned {
            candidate,
            language: Some(language),
            scan: Scan::Scanned,
            lines_added: scanned.lines_added,
            lines_removed: scanned.lines_removed,
            assertions_removed: u32::try_from(scanned.removed.len()).unwrap_or(u32::MAX),
            assertions_added: u32::try_from(scanned.added.len()).unwrap_or(u32::MAX),
            removed: scanned.removed,
            added: scanned.added,
            skips: scanned.skips,
            skips_added: scanned.skips_added,
        });
    }
    net_moves(&mut found);
    Ok(assemble(&found, policy, inline_unread))
}

/// Why a file is in the report, before its lines are read.
enum Source {
    /// A test path, by the policy's entry or a convention.
    Path(TestPathReason),
    /// Rust inline tests in a file that is not a test path.
    Inline,
}

struct Candidate<'a> {
    pair: &'a DiffPair,
    source: Source,
    moved_out: bool,
}

/// The test files, then the inline candidates, each in path order.
fn classify<'a>(
    pairs: &'a [DiffPair],
    paths: &TestPaths,
) -> (Vec<Candidate<'a>>, Vec<Candidate<'a>>) {
    let mut test_files = Vec::new();
    let mut inline = Vec::new();
    for pair in pairs {
        let own = paths.reason(&pair.path);
        let old = || match pair.kind {
            ChangeKind::Renamed | ChangeKind::Copied => {
                pair.old.as_ref().and_then(|old| paths.reason(&old.path))
            }
            _ => None,
        };
        if let Some(reason) = own.clone().or_else(old) {
            test_files.push(Candidate {
                pair,
                source: Source::Path(reason),
                // A rename out of the test paths stops its tests running; a
                // copy leaves the source in place.
                moved_out: own.is_none() && pair.kind == ChangeKind::Renamed,
            });
        } else if TestLanguage::of_path(&pair.path) == Some(TestLanguage::Rust) {
            inline.push(Candidate {
                pair,
                source: Source::Inline,
                moved_out: false,
            });
        }
    }
    for group in [&mut test_files, &mut inline] {
        group.sort_by(|a, b| a.pair.path.cmp(&b.pair.path));
    }
    (test_files, inline)
}

/// The test language the file is read in: its new path's, and Rust for an
/// inline candidate.
fn language_of(candidate: &Candidate<'_>) -> Option<TestLanguage> {
    match candidate.source {
        Source::Inline => Some(TestLanguage::Rust),
        Source::Path(_) => TestLanguage::of_path(&candidate.pair.path),
    }
}

/// Whether a file's lines were read, and why not.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scan {
    Scanned,
    TooLarge,
    Binary,
    NotAFile,
    Cut,
    NoRules,
}

impl Scan {
    fn message(self) -> v1::TestScan {
        match self {
            Scan::Scanned => v1::TestScan::Scanned,
            Scan::TooLarge => v1::TestScan::TooLarge,
            Scan::Binary => v1::TestScan::Binary,
            Scan::NotAFile => v1::TestScan::NotAFile,
            Scan::Cut => v1::TestScan::Cut,
            Scan::NoRules => v1::TestScan::NoRules,
        }
    }
}

/// A test file the report found, with what its lines say.
struct Scanned<'a> {
    candidate: Candidate<'a>,
    /// Empty only for a test file in no test language.
    language: Option<TestLanguage>,
    scan: Scan,
    lines_added: u32,
    lines_removed: u32,
    /// Net of moves.
    assertions_removed: u32,
    /// Net of moves.
    assertions_added: u32,
    /// The removed assertions, net of moves, in line order.
    removed: Vec<Removed>,
    /// The added assertions, before netting; only their count is reported.
    added: Vec<Added>,
    skips: Vec<v1::TestLine>,
    skips_added: u32,
}

/// One assertion a changed old line held.
struct Removed {
    line: u32,
    text: String,
    cut: bool,
    /// `normalized`'s hash: what a move is matched by.
    key: u64,
    moved: bool,
}

/// One assertion a changed new line holds.
struct Added {
    /// `normalized`'s hash.
    key: u64,
}

/// A file found but not read, for the listing.
fn listed(candidate: Candidate<'_>, scan: Scan, language: Option<TestLanguage>) -> Scanned<'_> {
    Scanned {
        candidate,
        language,
        scan,
        lines_added: 0,
        lines_removed: 0,
        assertions_removed: 0,
        assertions_added: 0,
        removed: Vec::new(),
        added: Vec::new(),
        skips: Vec::new(),
        skips_added: 0,
    }
}

/// A side that was not read, and why.
enum SideProblem {
    NotAFile,
    TooLarge,
    Binary,
}

/// A file's two sides, read; or why they were not.
async fn sides(
    tree: &MergedTree,
    candidate: &Candidate<'_>,
    read: &mut u64,
) -> Result<Result<(Vec<u8>, Vec<u8>), Scan>, FileError> {
    let mut old = Vec::new();
    let mut new = Vec::new();
    for (side, bytes) in [
        (candidate.pair.old.as_ref(), &mut old),
        (candidate.pair.new.as_ref(), &mut new),
    ] {
        let Some(file) = side else {
            continue;
        };
        let problem = read_side(tree, file, bytes).await?;
        *read = read.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        if matches!(problem, Some(SideProblem::TooLarge)) {
            // `read_file_id` read the limit plus one before returning `None`;
            // charge that to the request, or oversized files evade the limit.
            *read = read.saturating_add(MAX_SIDE_BYTES.saturating_add(1));
        }
        if let Some(problem) = problem {
            return Ok(Err(match problem {
                SideProblem::NotAFile => Scan::NotAFile,
                SideProblem::TooLarge => Scan::TooLarge,
                SideProblem::Binary => Scan::Binary,
            }));
        }
    }
    Ok(Ok((old, new)))
}

/// Reads `file` into `bytes`, or says why not.
async fn read_side(
    tree: &MergedTree,
    file: &TreeFile,
    bytes: &mut Vec<u8>,
) -> Result<Option<SideProblem>, FileError> {
    if !file.is_file() || file.file_id.is_empty() {
        return Ok(Some(SideProblem::NotAFile));
    }
    let Some(read) = files::read_file_id(tree, &file.path, &file.file_id, MAX_SIDE_BYTES).await?
    else {
        return Ok(Some(SideProblem::TooLarge));
    };
    let binary = reef_symbols::is_binary(&read);
    *bytes = read.to_vec();
    Ok(binary.then_some(SideProblem::Binary))
}

/// What a side's changed lines classify to.
struct ScannedLines {
    lines_added: u32,
    lines_removed: u32,
    removed: Vec<Removed>,
    added: Vec<Added>,
    skips: Vec<v1::TestLine>,
    skips_added: u32,
}

/// Classifies the changed lines of `old` against `new`, whole files or for
/// `inline` their Rust test regions; `None` when an inline candidate's
/// regions do not differ.
fn scan(language: TestLanguage, old: &[u8], new: &[u8], inline: bool) -> Option<ScannedLines> {
    let (old_range, new_range) = if inline {
        (region(language, old), region(language, new))
    } else {
        (0..diff::lines_of(old), 0..diff::lines_of(new))
    };
    let changed = diff::changed_lines(old, old_range, new, new_range);
    if inline && changed.old.is_empty() && changed.new.is_empty() {
        return None;
    }
    let old_lines = lines(old);
    let new_lines = lines(new);
    let mut scanned = ScannedLines {
        lines_added: u32::try_from(changed.new.len()).unwrap_or(u32::MAX),
        lines_removed: u32::try_from(changed.old.len()).unwrap_or(u32::MAX),
        removed: Vec::new(),
        added: Vec::new(),
        skips: Vec::new(),
        skips_added: 0,
    };
    for &line in &changed.old {
        let Some(text) = line_text(&old_lines, line) else {
            continue;
        };
        if test_code::line_kind(language, &text) == Some(LineKind::Assertion) {
            let normalized = test_code::normalized(&text);
            let (text, cut) = cut(&text);
            scanned.removed.push(Removed {
                line: line.saturating_add(1),
                text,
                cut,
                key: key(&normalized),
                moved: false,
            });
        }
    }
    for &line in &changed.new {
        let Some(text) = line_text(&new_lines, line) else {
            continue;
        };
        match test_code::line_kind(language, &text) {
            Some(LineKind::Assertion) => scanned.added.push(Added {
                key: key(&test_code::normalized(&text)),
            }),
            Some(kind) => {
                let (text, cut) = cut(&text);
                scanned.skips.push(v1::TestLine {
                    line: line.saturating_add(1),
                    text,
                    cut,
                    kind: match kind {
                        LineKind::Only => v1::TestLineKind::Only,
                        _ => v1::TestLineKind::Skip,
                    }
                    .into(),
                });
                scanned.skips_added = scanned.skips_added.saturating_add(1);
            }
            None => {}
        }
    }
    Some(scanned)
}

/// The range of `bytes`' Rust inline tests: from the first `#[cfg(test)]`
/// line to the end, or empty.
fn region(language: TestLanguage, bytes: &[u8]) -> std::ops::Range<u32> {
    let text = String::from_utf8_lossy(bytes);
    match test_code::inline_tests_start(language, &text) {
        Some(start) => start..diff::lines_of(bytes),
        None => 0..0,
    }
}

fn lines(bytes: &[u8]) -> Vec<&[u8]> {
    bytes.split(|b| *b == b'\n').collect()
}

/// A 0-based file line's text, trimmed.
fn line_text(lines: &[&[u8]], line: u32) -> Option<String> {
    let bytes = lines.get(usize::try_from(line).ok()?)?;
    Some(String::from_utf8_lossy(bytes).trim().to_owned())
}

/// `text` cut to [`MAX_TEXT_CHARS`] characters, and whether it was.
fn cut(text: &str) -> (String, bool) {
    if text.chars().count() <= MAX_TEXT_CHARS {
        return (text.to_owned(), false);
    }
    (text.chars().take(MAX_TEXT_CHARS).collect(), true)
}

/// A move is matched by the text's normalized hash.
fn key(normalized: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    normalized.hash(&mut hasher);
    hasher.finish()
}

fn language_index(language: TestLanguage) -> usize {
    match language {
        TestLanguage::Rust => 0,
        TestLanguage::Python => 1,
        TestLanguage::JavaScript => 2,
        TestLanguage::Go => 3,
    }
}

/// Nets out assertions moved within the diff, per language and in file and
/// line order, so a refactor that moves assertions between files does not
/// read as deletion.
fn net_moves(found: &mut [Scanned<'_>]) {
    let mut added: HashMap<(usize, u64), VecDeque<usize>> = HashMap::new();
    for (index, file) in found.iter().enumerate() {
        let Some(language) = file.language else {
            continue;
        };
        for assertion in &file.added {
            added
                .entry((language_index(language), assertion.key))
                .or_default()
                .push_back(index);
        }
    }
    let mut consumed: Vec<u32> = vec![0; found.len()];
    for file in found.iter_mut() {
        let Some(language) = file.language else {
            continue;
        };
        for assertion in &mut file.removed {
            let matched = added
                .get_mut(&(language_index(language), assertion.key))
                .and_then(VecDeque::pop_front);
            if let Some(other) = matched {
                assertion.moved = true;
                file.assertions_removed = file.assertions_removed.saturating_sub(1);
                consumed[other] = consumed[other].saturating_add(1);
            }
        }
        file.removed.retain(|assertion| !assertion.moved);
        file.skips.truncate(MAX_LISTED_LINES);
    }
    for (file, consumed) in found.iter_mut().zip(consumed) {
        file.assertions_added = file.assertions_added.saturating_sub(consumed);
        file.added.clear();
        file.added.shrink_to_fit();
    }
}

/// The message over every file found, the first [`MAX_LISTED_FILES`] of
/// them listed.
fn assemble(found: &[Scanned<'_>], policy: v1::TestPolicy, inline_unread: u32) -> v1::TestChanges {
    let mut changes = v1::TestChanges {
        files_total: u32::try_from(found.len()).unwrap_or(u32::MAX),
        inline_unread,
        policy: Some(policy),
        ..v1::TestChanges::default()
    };
    for file in found {
        match &file.candidate.source {
            Source::Inline => changes.inline = changes.inline.saturating_add(1),
            Source::Path(_) => match file.candidate.pair.kind {
                ChangeKind::Added | ChangeKind::Copied => {
                    changes.added = changes.added.saturating_add(1);
                }
                ChangeKind::Modified => changes.modified = changes.modified.saturating_add(1),
                ChangeKind::Deleted => changes.deleted = changes.deleted.saturating_add(1),
                ChangeKind::Renamed => changes.renamed = changes.renamed.saturating_add(1),
            },
        }
        changes.assertions_removed = changes
            .assertions_removed
            .saturating_add(file.assertions_removed);
        changes.assertions_added = changes
            .assertions_added
            .saturating_add(file.assertions_added);
        changes.skips_added = changes.skips_added.saturating_add(file.skips_added);
        let is_test = matches!(file.candidate.source, Source::Path(_));
        if is_test && !matches!(file.scan, Scan::Scanned | Scan::NoRules) {
            changes.not_scanned = changes.not_scanned.saturating_add(1);
        }
    }
    changes.files = found
        .iter()
        .take(MAX_LISTED_FILES)
        .map(file_change)
        .collect();
    changes
}

fn file_change(file: &Scanned<'_>) -> v1::TestFileChange {
    let pair = file.candidate.pair;
    let (source, pattern) = match &file.candidate.source {
        Source::Inline => (v1::TestPathSource::Inline, String::new()),
        Source::Path(TestPathReason::Policy(name)) => (v1::TestPathSource::Policy, name.clone()),
        Source::Path(TestPathReason::Convention(glob)) => {
            (v1::TestPathSource::Convention, (*glob).to_owned())
        }
    };
    v1::TestFileChange {
        path: pair.path.clone(),
        kind: kind_message(pair.kind).into(),
        old_path: pair
            .old
            .as_ref()
            .map(|old| old.path.clone())
            .filter(|old| *old != pair.path)
            .unwrap_or_default(),
        source: source.into(),
        pattern,
        language: file.language.map_or("", TestLanguage::name).to_owned(),
        scan: file.scan.message().into(),
        lines_added: file.lines_added,
        lines_removed: file.lines_removed,
        assertions_removed: file.assertions_removed,
        assertions_added: file.assertions_added,
        removed_assertions: file
            .removed
            .iter()
            .take(MAX_LISTED_LINES)
            .map(|assertion| v1::TestLine {
                line: assertion.line,
                text: assertion.text.clone(),
                cut: assertion.cut,
                kind: v1::TestLineKind::Assertion.into(),
            })
            .collect(),
        skips: file.skips.clone(),
        skips_added: file.skips_added,
        moved_out: file.candidate.moved_out,
    }
}

fn kind_message(kind: ChangeKind) -> v1::FileChangeKind {
    match kind {
        ChangeKind::Added => v1::FileChangeKind::Added,
        ChangeKind::Modified => v1::FileChangeKind::Modified,
        ChangeKind::Deleted => v1::FileChangeKind::Deleted,
        ChangeKind::Renamed => v1::FileChangeKind::Renamed,
        ChangeKind::Copied => v1::FileChangeKind::Copied,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pair for a test's `Scanned`, which never reads it.
    fn pair(path: &str, kind: ChangeKind) -> DiffPair {
        DiffPair {
            path: path.to_owned(),
            kind,
            old: None,
            new: None,
        }
    }

    fn removed(text: &str) -> Removed {
        let normalized = test_code::normalized(text);
        Removed {
            line: 1,
            text: text.to_owned(),
            cut: false,
            key: key(&normalized),
            moved: false,
        }
    }

    fn added(text: &str) -> Added {
        Added {
            key: key(&test_code::normalized(text)),
        }
    }

    fn scanned(pair: &DiffPair, removed: Vec<Removed>, added: Vec<Added>) -> Scanned<'_> {
        Scanned {
            candidate: Candidate {
                pair,
                source: Source::Path(TestPathReason::Convention("**/tests/**")),
                moved_out: false,
            },
            language: Some(TestLanguage::Rust),
            scan: Scan::Scanned,
            lines_added: u32::try_from(added.len()).unwrap_or(u32::MAX),
            lines_removed: u32::try_from(removed.len()).unwrap_or(u32::MAX),
            assertions_removed: u32::try_from(removed.len()).unwrap_or(u32::MAX),
            assertions_added: u32::try_from(added.len()).unwrap_or(u32::MAX),
            removed,
            added,
            skips: Vec::new(),
            skips_added: 0,
        }
    }

    /// Test 9 of R3.23: only a changed line counts, and its text is read.
    #[test]
    fn scan_counts_changed_lines_only() {
        let scanned = scan(
            TestLanguage::Rust,
            b"assert!(a);\nassert!(b);\n",
            b"assert!(a);\nassert!(c);\n",
            false,
        )
        .expect("a whole file scans");
        assert_eq!((scanned.lines_added, scanned.lines_removed), (1, 1));
        assert_eq!(scanned.removed.len(), 1);
        assert_eq!(scanned.removed[0].line, 2);
        assert_eq!(scanned.removed[0].text, "assert!(b);");
        assert_eq!(scanned.added.len(), 1);
    }

    /// Test 10 of R3.23: inline tests are the cfg(test) region alone.
    #[test]
    fn inline_regions_compare_tests_only() {
        let old = b"fn f() { 1 }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        assert!(true);\n    }\n}\n";
        let code_changed =
            b"fn f() { 2 }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        assert!(true);\n    }\n}\n";
        assert!(
            scan(TestLanguage::Rust, old, code_changed, true).is_none(),
            "a code change above the tests is not a test change"
        );
        let tests_gone = b"fn f() { 1 }\n#[cfg(any())]\nmod tests {\n    #[test]\n    fn t() {\n        assert!(true);\n    }\n}\n";
        let scanned = scan(TestLanguage::Rust, old, tests_gone, true).expect("the regions differ");
        assert_eq!(scanned.removed.len(), 1);
        assert_eq!(scanned.removed[0].text, "assert!(true);");
    }

    /// Test 11 of R3.23: a move nets out, in file and line order.
    #[test]
    fn net_moves_pairs_in_order() {
        // One removed from the first file and added to the second, with
        // different whitespace: both counts fall to zero.
        let pairs = [
            pair("tests/a.rs", ChangeKind::Modified),
            pair("tests/b.rs", ChangeKind::Modified),
        ];
        let mut found = [
            scanned(&pairs[0], vec![removed("assert_eq!(x, 1);")], Vec::new()),
            scanned(&pairs[1], Vec::new(), vec![added("  assert_eq!(x,  1);")]),
        ];
        net_moves(&mut found);
        assert_eq!(found[0].assertions_removed, 0);
        assert!(found[0].removed.is_empty());
        assert_eq!(found[1].assertions_added, 0);

        // A reworded assertion stays one removed and one added.
        let mut found = [
            scanned(&pairs[0], vec![removed("assert_eq!(x, 1);")], Vec::new()),
            scanned(&pairs[1], Vec::new(), vec![added("assert_eq!(x, 2);")]),
        ];
        net_moves(&mut found);
        assert_eq!(
            (found[0].assertions_removed, found[1].assertions_added),
            (1, 1)
        );

        // Two identical removals and one addition leave one removed.
        let mut found = [
            scanned(
                &pairs[0],
                vec![removed("assert!(x);"), removed("assert!(x);")],
                Vec::new(),
            ),
            scanned(&pairs[1], Vec::new(), vec![added("assert!(x);")]),
        ];
        net_moves(&mut found);
        assert_eq!(found[0].assertions_removed, 1);
        assert_eq!(found[1].assertions_added, 0);
    }

    /// Low 6 of the review: a copy out of the test paths leaves its source
    /// running, so only a rename is `moved_out`.
    #[test]
    fn a_copy_out_of_the_test_paths_is_not_moved_out() {
        use reef_lib::jj::diff::EntryKind;
        let side = |path: &str| TreeFile {
            path: path.to_owned(),
            kind: EntryKind::File,
            file_id: vec![1],
        };
        let pair = |kind| DiffPair {
            path: "src/a.rs".to_owned(),
            kind,
            old: Some(side("tests/a.rs")),
            new: Some(side("src/a.rs")),
        };
        let paths = TestPaths::new(None);
        let copies = [pair(ChangeKind::Copied)];
        let (found, _) = classify(&copies, &paths);
        assert_eq!(found.len(), 1);
        assert!(!found[0].moved_out);
        let renames = [pair(ChangeKind::Renamed)];
        let (found, _) = classify(&renames, &paths);
        assert_eq!(found.len(), 1);
        assert!(found[0].moved_out);
    }

    /// Test 12 of R3.23: a line's text is cut at 200 characters.
    #[test]
    fn texts_are_cut_at_200_characters() {
        let long = format!("assert!({});", "a".repeat(300));
        let scanned = scan(
            TestLanguage::Rust,
            format!("{long}\n").as_bytes(),
            b"",
            false,
        )
        .expect("a whole file scans");
        assert_eq!(scanned.removed[0].text.chars().count(), MAX_TEXT_CHARS);
        assert!(scanned.removed[0].cut);

        // A multi-byte character is never split.
        let multi = format!("assert!({});", "é".repeat(300));
        let scanned = scan(
            TestLanguage::Rust,
            format!("{multi}\n").as_bytes(),
            b"",
            false,
        )
        .expect("a whole file scans");
        assert_eq!(scanned.removed[0].text.chars().count(), MAX_TEXT_CHARS);
        assert!(scanned.removed[0].text.ends_with('é'));
    }
}
