//! Conflict intent signals (R3.29, ADR 0114; `docs/conflicts.md`, "What to
//! build, or how").
//!
//! Two line patterns that often mean the sides of a conflict want different
//! behavior: one side removes what another changes, and two sides replace
//! the same test assertion differently. Reef reads them on every
//! `GetConflict`, from the hunks the resolver and the conflict page already
//! read, and stores nothing.
//!
//! They are advice, never a verdict. A pattern cannot see a disagreement
//! about a value (`retry_limit` returning 5 or 10 matches no pattern), and a
//! removal is as likely a refactor that moved the code. So a signal never
//! blocks, never changes a tier or an attempt, and every surface says it is
//! found by pattern. Only the conventional test paths are read, not the
//! destination policy's `[[independent_tests]]` globs: loading the policy on
//! every read costs more than a hint is worth.

use std::collections::{BTreeMap, BTreeSet};

use reef_api::v1;
use reef_policy::test_code::{self, LineKind, TestLanguage, TestPaths};

/// The intent signals of one conflicted file (R3.29): patterns that often
/// mean the sides want different behavior. Found by pattern, never a block.
///
/// `roles[i]` is term `i`'s role, from `Conflict.terms`; an empty `roles` (a
/// `too_wide` conflict) gives no signals. Only the hunk-level patterns need
/// `file.hunks`.
pub fn of(file: &v1::ConflictFile, roles: &[v1::ConflictTermRole]) -> Vec<v1::IntentSignal> {
    if roles.is_empty() {
        return Vec::new();
    }
    let mut signals = Vec::new();
    if file.kind() == v1::ConflictFileKind::ModifyDelete {
        signals.push(removal_of_file(file, roles));
    }
    // Where each side's inline tests start needs its whole rebuilt text, so
    // it is read once for the file, not once per hunk.
    let tests = InTests::of(file, roles);
    for (index, hunk) in file.hunks.iter().enumerate() {
        if hunk.resolved {
            continue;
        }
        let index = u32::try_from(index).unwrap_or(u32::MAX);
        if let Some(signal) = removal_of_hunk(index, hunk, roles) {
            signals.push(signal);
        }
        if let Some(signal) = assertions_of_hunk(index, hunk, roles, &tests) {
            signals.push(signal);
        }
    }
    signals
}

/// Term `index`'s role, when `roles` names it.
fn role_of(roles: &[v1::ConflictTermRole], index: u32) -> Option<v1::ConflictTermRole> {
    usize::try_from(index)
        .ok()
        .and_then(|index| roles.get(index).copied())
}

fn is_side(roles: &[v1::ConflictTermRole], index: u32) -> bool {
    role_of(roles, index) == Some(v1::ConflictTermRole::Side)
}

fn is_base(roles: &[v1::ConflictTermRole], index: u32) -> bool {
    role_of(roles, index) == Some(v1::ConflictTermRole::Base)
}

fn signal(kind: v1::IntentSignalKind, hunk: Option<u32>, terms: Vec<u32>) -> v1::IntentSignal {
    let mut signal = v1::IntentSignal {
        terms,
        hunk,
        ..v1::IntentSignal::default()
    };
    signal.set_kind(kind);
    signal
}

/// A `MODIFY_DELETE` file: every side whose value is absent, then every side
/// whose value is a file no base holds.
fn removal_of_file(file: &v1::ConflictFile, roles: &[v1::ConflictTermRole]) -> v1::IntentSignal {
    let mutation = |value: &v1::ConflictValue| value.r#type;
    let base_ids: BTreeSet<&str> = file
        .terms
        .iter()
        .filter(|value| is_base(roles, value.index))
        .map(|value| value.id.as_str())
        .filter(|id| !id.is_empty())
        .collect();
    let mut terms = Vec::new();
    for value in &file.terms {
        if is_side(roles, value.index) && mutation(value) == v1::ConflictValueType::Absent as i32 {
            terms.push(value.index);
        }
    }
    for value in &file.terms {
        if is_side(roles, value.index)
            && mutation(value) == v1::ConflictValueType::File as i32
            && !base_ids.contains(value.id.as_str())
        {
            terms.push(value.index);
        }
    }
    signal(v1::IntentSignalKind::Removal, None, terms)
}

/// The one conflicted hunk's `(side, base, side)` terms, when it has exactly
/// those three in that role order.
fn side_base_side<'a>(
    hunk: &'a v1::ConflictHunk,
    roles: &[v1::ConflictTermRole],
) -> Option<(
    &'a v1::ConflictHunkTerm,
    &'a v1::ConflictHunkTerm,
    &'a v1::ConflictHunkTerm,
)> {
    let [left, base, right] = hunk.terms.as_slice() else {
        return None;
    };
    (is_side(roles, left.index) && is_base(roles, base.index) && is_side(roles, right.index))
        .then_some((left, base, right))
}

/// A hunk one side emptied while the other side changed it: the empty side,
/// then the changing one.
fn removal_of_hunk(
    index: u32,
    hunk: &v1::ConflictHunk,
    roles: &[v1::ConflictTermRole],
) -> Option<v1::IntentSignal> {
    let (left, base, right) = side_base_side(hunk, roles)?;
    if base.text.is_empty() {
        return None;
    }
    let emptied = |side: &v1::ConflictHunkTerm, other: &v1::ConflictHunkTerm| {
        side.text.is_empty() && !other.text.is_empty() && other.text != base.text
    };
    if emptied(left, right) {
        return Some(signal(
            v1::IntentSignalKind::Removal,
            Some(index),
            vec![left.index, right.index],
        ));
    }
    if emptied(right, left) {
        return Some(signal(
            v1::IntentSignalKind::Removal,
            Some(index),
            vec![right.index, left.index],
        ));
    }
    None
}

/// A side's rebuilt text: the resolved hunks' texts and that side's
/// conflicted texts, in order (`docs/conflicts.md`).
fn rebuilt(file: &v1::ConflictFile, term: u32) -> String {
    let mut text = String::new();
    for hunk in &file.hunks {
        if hunk.resolved {
            text.push_str(&hunk.text);
        } else if let Some(side) = hunk.terms.iter().find(|side| side.index == term) {
            text.push_str(&side.text);
        }
    }
    text
}

/// The normalized assertion lines of `text`.
fn assertions_of(text: &str, language: TestLanguage) -> BTreeSet<String> {
    text.lines()
        .filter(|line| test_code::line_kind(language, line) == Some(LineKind::Assertion))
        .map(test_code::normalized)
        .collect()
}

/// A file's test facts (R3.29), read once: whether its path is a test's by
/// convention, and where each side's inline tests start.
struct InTests {
    by_path: bool,
    language: Option<TestLanguage>,
    /// Each side's `inline_tests_start`, by term index.
    inline: BTreeMap<u32, Option<u32>>,
}

impl InTests {
    fn of(file: &v1::ConflictFile, roles: &[v1::ConflictTermRole]) -> InTests {
        let by_path = TestPaths::new(None).reason(&file.path).is_some();
        let language = TestLanguage::of_path(&file.path);
        let mut inline = BTreeMap::new();
        if !by_path && language == Some(TestLanguage::Rust) {
            for (index, role) in roles.iter().enumerate() {
                if *role != v1::ConflictTermRole::Side {
                    continue;
                }
                let index = u32::try_from(index).unwrap_or(u32::MAX);
                inline.insert(
                    index,
                    test_code::inline_tests_start(TestLanguage::Rust, &rebuilt(file, index)),
                );
            }
        }
        InTests {
            by_path,
            language,
            inline,
        }
    }

    fn language(&self) -> Option<TestLanguage> {
        self.language
    }

    /// Whether `hunk` is a test's: a conventional path, or a Rust hunk past
    /// the inline tests' start on both sides.
    fn holds(&self, sides: [&v1::ConflictHunkTerm; 2]) -> bool {
        if self.by_path {
            return true;
        }
        if self.language != Some(TestLanguage::Rust) {
            return false;
        }
        sides.iter().all(|side| {
            self.inline
                .get(&side.index)
                .copied()
                .flatten()
                .is_some_and(|start| side.start_line > start)
        })
    }
}

/// Two sides that replace or remove the same base assertion with different
/// ones.
fn assertions_of_hunk(
    index: u32,
    hunk: &v1::ConflictHunk,
    roles: &[v1::ConflictTermRole],
    tests: &InTests,
) -> Option<v1::IntentSignal> {
    let (left, base, right) = side_base_side(hunk, roles)?;
    let language = tests.language()?;
    if !tests.holds([left, right]) {
        return None;
    }
    let of_base = assertions_of(&base.text, language);
    let of_left = assertions_of(&left.text, language);
    let of_right = assertions_of(&right.text, language);
    let dropped_left: BTreeSet<&String> = of_base.difference(&of_left).collect();
    let dropped_right: BTreeSet<&String> = of_base.difference(&of_right).collect();
    let added_left: BTreeSet<&String> = of_left.difference(&of_base).collect();
    let added_right: BTreeSet<&String> = of_right.difference(&of_base).collect();
    let shared_base = dropped_left.intersection(&dropped_right).next().is_some();
    let differ = added_left != added_right;
    let union_not_empty = !added_left.is_empty() || !added_right.is_empty();
    (shared_base && differ && union_not_empty).then(|| {
        signal(
            v1::IntentSignalKind::Assertions,
            Some(index),
            vec![left.index, right.index],
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A conflicted hunk of one `(index, text)` per term.
    fn hunk(start: u32, texts: &[(u32, &str)]) -> v1::ConflictHunk {
        v1::ConflictHunk {
            resolved: false,
            terms: texts
                .iter()
                .map(|(index, text)| v1::ConflictHunkTerm {
                    index: *index,
                    text: (*text).to_owned(),
                    start_line: start,
                    line_count: u32::try_from(text.lines().count()).unwrap_or(0),
                })
                .collect(),
            ..v1::ConflictHunk::default()
        }
    }

    fn conflicted_file(
        path: &str,
        kind: v1::ConflictFileKind,
        hunks: Vec<v1::ConflictHunk>,
    ) -> v1::ConflictFile {
        let mut file = v1::ConflictFile {
            path: path.to_owned(),
            hunks,
            ..v1::ConflictFile::default()
        };
        file.set_kind(kind);
        file
    }

    fn value(index: u32, kind: v1::ConflictValueType, id: &str) -> v1::ConflictValue {
        let mut value = v1::ConflictValue {
            index,
            id: id.to_owned(),
            ..v1::ConflictValue::default()
        };
        value.set_type(kind);
        value
    }

    const ROLES: [v1::ConflictTermRole; 3] = [
        v1::ConflictTermRole::Side,
        v1::ConflictTermRole::Base,
        v1::ConflictTermRole::Side,
    ];

    fn kinds(signals: &[v1::IntentSignal]) -> Vec<(v1::IntentSignalKind, Option<u32>, Vec<u32>)> {
        signals
            .iter()
            .map(|signal| (signal.kind(), signal.hunk, signal.terms.clone()))
            .collect()
    }

    /// R3.29 test 4: the spike's exact texts.
    #[test]
    fn the_spike_scene() {
        // tests/limits.rs: both sides replace the same assertion.
        let limits = conflicted_file(
            "tests/limits.rs",
            v1::ConflictFileKind::Content,
            vec![
                v1::ConflictHunk {
                    resolved: true,
                    text: "use reef_spike;\n\n".to_owned(),
                    ..v1::ConflictHunk::default()
                },
                hunk(
                    1,
                    &[
                        (
                            0,
                            "fn retry_limit_is_five() {\n    assert_eq!(reef_spike::retry_limit(), 5);\n",
                        ),
                        (
                            1,
                            "fn retry_limit_is_five() {\n    assert_eq!(reef_spike::retry_limit(), 3);\n",
                        ),
                        (
                            2,
                            "fn retry_limit_is_five() {\n    assert_eq!(reef_spike::retry_limit(), 10);\n",
                        ),
                    ],
                ),
            ],
        );
        assert_eq!(
            kinds(&of(&limits, &ROLES)),
            [(v1::IntentSignalKind::Assertions, Some(1), vec![0, 2])]
        );
        // src/lib.rs: a value, invisible to any line pattern.
        let lib = conflicted_file(
            "src/lib.rs",
            v1::ConflictFileKind::Content,
            vec![hunk(4, &[(0, "    5\n"), (1, "    3\n"), (2, "    10\n")])],
        );
        assert_eq!(of(&lib, &ROLES), []);
        // src/legacy.rs: side 0 deleted it, side 2 changed it.
        let legacy = conflicted_file(
            "src/legacy.rs",
            v1::ConflictFileKind::ModifyDelete,
            Vec::new(),
        );
        let legacy = v1::ConflictFile {
            terms: vec![
                value(0, v1::ConflictValueType::Absent, ""),
                value(1, v1::ConflictValueType::File, "base"),
                value(2, v1::ConflictValueType::File, "changed"),
            ],
            ..legacy
        };
        assert_eq!(
            kinds(&of(&legacy, &ROLES)),
            [(v1::IntentSignalKind::Removal, None, vec![0, 2])]
        );
    }

    #[test]
    fn both_sides_adding_different_assertions_is_no_signal() {
        let file = conflicted_file(
            "tests/limits.rs",
            v1::ConflictFileKind::Content,
            vec![hunk(
                1,
                &[
                    (0, "assert_eq!(a, 1);\nassert_eq!(b, 1);\n"),
                    (1, "assert_eq!(a, 1);\n"),
                    (2, "assert_eq!(a, 1);\nassert_eq!(c, 1);\n"),
                ],
            )],
        );
        assert_eq!(of(&file, &ROLES), []);
    }

    #[test]
    fn one_side_changing_an_assertion_is_no_signal() {
        let file = conflicted_file(
            "tests/limits.rs",
            v1::ConflictFileKind::Content,
            vec![hunk(
                1,
                &[
                    (0, "assert_eq!(a, 1);\n"),
                    (1, "assert_eq!(a, 0);\n"),
                    (2, "assert_eq!(a, 0);\n"),
                ],
            )],
        );
        assert_eq!(of(&file, &ROLES), []);
    }

    #[test]
    fn an_assertion_outside_the_inline_tests_is_no_signal() {
        let texts = [
            (0, "    assert_eq!(a, 1);\n"),
            (1, "    assert_eq!(a, 0);\n"),
            (2, "    assert_eq!(a, 2);\n"),
        ];
        let outside = conflicted_file(
            "src/main.rs",
            v1::ConflictFileKind::Content,
            vec![hunk(4, &texts)],
        );
        assert_eq!(of(&outside, &ROLES), []);
        let inside = conflicted_file(
            "src/main.rs",
            v1::ConflictFileKind::Content,
            vec![
                v1::ConflictHunk {
                    resolved: true,
                    text: "#[cfg(test)]\nmod tests {\n".to_owned(),
                    ..v1::ConflictHunk::default()
                },
                hunk(3, &texts),
            ],
        );
        assert_eq!(
            kinds(&of(&inside, &ROLES)),
            [(v1::IntentSignalKind::Assertions, Some(1), vec![0, 2])]
        );
    }

    /// R3.29 finding: the inline test check reads each side's rebuilt text
    /// once, and a side whose rebuilt text has no inline tests leaves the
    /// pair outside them even when the other side is inside.
    #[test]
    fn inline_tests_on_one_side_only_is_no_signal() {
        let file = conflicted_file(
            "src/main.rs",
            v1::ConflictFileKind::Content,
            vec![
                // One side's conflicted text opens the inline tests; the
                // other's does not, so only one side's rebuilt text has them.
                hunk(
                    1,
                    &[
                        (0, "#[cfg(test)]\nmod tests {\n"),
                        (1, ""),
                        (2, "mod tests {\n"),
                    ],
                ),
                hunk(
                    2,
                    &[
                        (0, "    assert_eq!(a, 1);\n"),
                        (1, "    assert_eq!(a, 0);\n"),
                        (2, "    assert_eq!(a, 2);\n"),
                    ],
                ),
            ],
        );
        assert_eq!(of(&file, &ROLES), []);
    }

    #[test]
    fn one_side_emptying_a_hunk_is_a_removal() {
        let file = conflicted_file(
            "src/lib.rs",
            v1::ConflictFileKind::Content,
            vec![hunk(1, &[(0, ""), (1, "one\ntwo\n"), (2, "one\nthree\n")])],
        );
        assert_eq!(
            kinds(&of(&file, &ROLES)),
            [(v1::IntentSignalKind::Removal, Some(0), vec![0, 2])]
        );
        // Both at once is a rewrite, not a removal; four terms are not the
        // three a hunk-level pattern reads.
        let both = conflicted_file(
            "src/lib.rs",
            v1::ConflictFileKind::Content,
            vec![hunk(1, &[(0, ""), (1, "one\n"), (2, "")])],
        );
        assert_eq!(of(&both, &ROLES), []);
        let four = conflicted_file(
            "src/lib.rs",
            v1::ConflictFileKind::Content,
            vec![v1::ConflictHunk {
                resolved: false,
                terms: vec![
                    v1::ConflictHunkTerm {
                        index: 0,
                        text: String::new(),
                        start_line: 1,
                        ..v1::ConflictHunkTerm::default()
                    },
                    v1::ConflictHunkTerm {
                        index: 1,
                        text: "one\n".to_owned(),
                        start_line: 1,
                        ..v1::ConflictHunkTerm::default()
                    },
                    v1::ConflictHunkTerm {
                        index: 2,
                        text: "two\n".to_owned(),
                        start_line: 1,
                        ..v1::ConflictHunkTerm::default()
                    },
                    v1::ConflictHunkTerm {
                        index: 3,
                        text: "three\n".to_owned(),
                        start_line: 1,
                        ..v1::ConflictHunkTerm::default()
                    },
                ],
                ..v1::ConflictHunk::default()
            }],
        );
        assert_eq!(of(&four, &ROLES), []);
        assert_eq!(of(&file, &[]), []);
    }
}
