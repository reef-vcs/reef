//! Test paths and test lines (R3.23): which of a diff's files are tests, and
//! what its changed lines do to them, by path and by line pattern. Pure: no
//! I/O, so the daemon's report reads with it and a test checks it alone.
//!
//! A path is a test path by the destination policy's `[[independent_tests]]`
//! `tests` globs first (R3.24), then by [`CONVENTIONS`]. A line is an
//! assertion, a skip or a focus by its language's patterns. Neither is a
//! test run: an assertion behind a helper is not seen.

use std::sync::LazyLock;

use regex::{Regex, RegexSet};

use crate::format::{Entry, Policy};
use crate::glob::Patterns;

/// Paths Reef reads as tests in any repository (R3.23), in the order a
/// reason names them. ASCII case-insensitive, as every policy glob.
pub const CONVENTIONS: [&str; 8] = [
    "**/tests/**",
    "**/test/**",
    "**/__tests__/**",
    "**/testdata/**",
    "**/*_test.go",
    "**/{test_*,*_test}.py",
    "**/conftest.py",
    "**/*.{test,spec}.{js,jsx,mjs,cjs,ts,tsx,mts,cts}",
];

/// The languages whose test lines Reef reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TestLanguage {
    /// Rust.
    Rust,
    /// Python.
    Python,
    /// JavaScript and TypeScript.
    JavaScript,
    /// Go.
    Go,
}

impl TestLanguage {
    /// By the path's extension (the table in R3.23's brief); `None`
    /// otherwise.
    pub fn of_path(path: &str) -> Option<TestLanguage> {
        let name = path.rsplit('/').next().unwrap_or(path);
        let (_, extension) = name.rsplit_once('.')?;
        let language = match extension.to_ascii_lowercase().as_str() {
            "rs" => TestLanguage::Rust,
            "py" => TestLanguage::Python,
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => TestLanguage::JavaScript,
            "go" => TestLanguage::Go,
            _ => return None,
        };
        Some(language)
    }

    /// `rust`, `python`, `javascript` or `go`.
    pub const fn name(self) -> &'static str {
        match self {
            TestLanguage::Rust => "rust",
            TestLanguage::Python => "python",
            TestLanguage::JavaScript => "javascript",
            TestLanguage::Go => "go",
        }
    }
}

/// Why a path is a test path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TestPathReason {
    /// An `[[independent_tests]]` entry, by name.
    Policy(String),
    /// One of [`CONVENTIONS`].
    Convention(&'static str),
}

/// The test paths of one request: a policy's entries, then the conventions.
pub struct TestPaths {
    entries: Vec<(String, Patterns, Patterns)>,
    conventions: Patterns,
}

impl TestPaths {
    /// The conventions, and `policy`'s `[[independent_tests]]` entries.
    pub fn new(policy: Option<&Policy>) -> TestPaths {
        let entries = policy.map_or_else(Vec::new, |policy| {
            policy
                .entries
                .iter()
                .filter_map(|entry| match entry {
                    Entry::IndependentTests(independent) => Some((
                        independent.name.clone(),
                        independent.tests.clone(),
                        independent.except.clone(),
                    )),
                    _ => None,
                })
                .collect()
        });
        TestPaths {
            entries,
            conventions: conventions().clone(),
        }
    }

    /// Why `path` is a test path, or `None`: the first entry whose `tests`
    /// match and `except` does not, else the first convention that matches.
    pub fn reason(&self, path: &str) -> Option<TestPathReason> {
        for (name, tests, except) in &self.entries {
            if !except.matches(path) && tests.matches(path) {
                return Some(TestPathReason::Policy(name.clone()));
            }
        }
        let index = self.conventions.first_match(path)?;
        Some(TestPathReason::Convention(CONVENTIONS[index]))
    }
}

/// The conventions, compiled once.
fn conventions() -> &'static Patterns {
    static COMPILED: LazyLock<Patterns> = LazyLock::new(|| match Patterns::new(CONVENTIONS) {
        Ok(patterns) => patterns,
        // A convention is a literal above, and a test compiles every one.
        Err(error) => panic!("a convention does not compile: {error}"),
    });
    &COMPILED
}

/// What a test line is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    /// An assertion.
    Assertion,
    /// A test skipped, ignored or marked expected to fail.
    Skip,
    /// A test focused, so the ones around it stop running.
    Only,
}

/// One language's line patterns, compiled once.
struct Rules {
    assertions: RegexSet,
    skips: RegexSet,
    onlys: RegexSet,
}

fn rules(language: TestLanguage) -> &'static Rules {
    static RULES: LazyLock<[Rules; 4]> = LazyLock::new(|| {
        [
            compile(TestLanguage::Rust),
            compile(TestLanguage::Python),
            compile(TestLanguage::JavaScript),
            compile(TestLanguage::Go),
        ]
    });
    let index = match language {
        TestLanguage::Rust => 0,
        TestLanguage::Python => 1,
        TestLanguage::JavaScript => 2,
        TestLanguage::Go => 3,
    };
    &RULES[index]
}

fn compile(language: TestLanguage) -> Rules {
    let (assertions, skips, onlys): (&[&str], &[&str], &[&str]) = match language {
        TestLanguage::Rust => (
            &[
                r"\b(?:debug_|prop_)?assert(?:_[a-z0-9_]+)?!\s*[(\[{]",
                r"^#\[should_panic\b",
            ],
            &[r"^#\[ignore\b"],
            &[],
        ),
        TestLanguage::Python => (
            &[
                r"^assert\b",
                r"\bself\.assert[A-Z][A-Za-z]*\s*\(",
                r"\bself\.fail\s*\(",
                r"\bpytest\.raises\s*\(",
            ],
            &[
                r"^@(?:pytest\.mark\.(?:skip|skipif|xfail)|unittest\.(?:skip|skipIf|skipUnless|expectedFailure))\b",
                r"\bpytest\.skip\s*\(",
                r"\bself\.skipTest\s*\(",
            ],
            &[],
        ),
        TestLanguage::JavaScript => (
            &[
                r"\bexpect\s*(?:\(|\.[a-z]+\s*\()",
                r"\bassert\s*(?:\(|\.[A-Za-z]+\s*\()",
            ],
            &[
                r"\b(?:it|test|describe|suite|context)\.(?:skip|todo|fixme)\s*\(",
                r"\bx(?:it|test|describe)\s*\(",
            ],
            &[
                r"\b(?:it|test|describe|suite|context)\.only\s*\(",
                r"\bf(?:it|describe)\s*\(",
            ],
        ),
        TestLanguage::Go => (
            &[
                r"\bt\.(?:Error|Errorf|Fatal|Fatalf|Fail|FailNow)\s*\(",
                r"\b(?:assert|require)\.[A-Z][A-Za-z]*\s*\(",
            ],
            &[r"\bt\.(?:Skip|Skipf|SkipNow)\s*\("],
            &[],
        ),
    };
    Rules {
        assertions: set(assertions),
        skips: set(skips),
        onlys: set(onlys),
    }
}

fn set(patterns: &[&str]) -> RegexSet {
    match RegexSet::new(patterns) {
        Ok(set) => set,
        // Every pattern is a literal above, and a test compiles them all.
        Err(error) => panic!("a test line pattern does not compile: {error}"),
    }
}

/// What `line` (one line, any whitespace around it) is in `language`, or
/// `None`, a comment line included.
pub fn line_kind(language: TestLanguage, line: &str) -> Option<LineKind> {
    let line = line.trim();
    if line.is_empty() || is_comment(language, line) {
        return None;
    }
    let rules = rules(language);
    if rules.assertions.is_match(line) {
        Some(LineKind::Assertion)
    } else if rules.skips.is_match(line) {
        Some(LineKind::Skip)
    } else if rules.onlys.is_match(line) {
        Some(LineKind::Only)
    } else {
        None
    }
}

/// Whether a trimmed line starts a comment in `language`.
fn is_comment(language: TestLanguage, line: &str) -> bool {
    const C_LIKE: [&str; 3] = ["//", "/*", "*"];
    const PYTHON: [&str; 1] = ["#"];
    let prefixes: &[&str] = match language {
        TestLanguage::Rust | TestLanguage::JavaScript | TestLanguage::Go => &C_LIKE,
        TestLanguage::Python => &PYTHON,
    };
    prefixes.iter().any(|prefix| line.starts_with(prefix))
}

/// `line` trimmed, with every run of whitespace one space: what a move is
/// matched by.
pub fn normalized(line: &str) -> String {
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The 0-based line where `text`'s inline tests start (Rust: the first
/// `#[cfg(test)]` or `#[cfg(all(test, …))]` line), or `None`.
pub fn inline_tests_start(language: TestLanguage, text: &str) -> Option<u32> {
    static CFG_TEST: LazyLock<Regex> =
        LazyLock::new(
            || match Regex::new(r"(?m)^[ \t]*#\[cfg\((?:all\()?test\b") {
                Ok(regex) => regex,
                Err(error) => panic!("the cfg(test) pattern does not compile: {error}"),
            },
        );
    if language != TestLanguage::Rust {
        return None;
    }
    let at = CFG_TEST.find(text)?;
    Some(u32::try_from(text[..at.start()].matches('\n').count()).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The brief's minimal valid policy, from the authorship corpus.
    const CORPUS: &str = include_str!("../tests/corpus/authorship.toml");

    /// Test 2 of R3.23: the conventions name test paths and nothing else.
    #[test]
    fn conventions_name_test_paths() {
        let paths = TestPaths::new(None);
        let named = |path: &str| match paths.reason(path) {
            Some(TestPathReason::Convention(pattern)) => pattern,
            other => panic!("{path}: {other:?}"),
        };
        assert_eq!(named("crates/x/tests/a.rs"), "**/tests/**");
        assert_eq!(named("Tests/A.swift"), "**/tests/**");
        assert_eq!(named("src/test/java/A.java"), "**/test/**");
        assert_eq!(
            named("web/src/a.test.tsx"),
            "**/*.{test,spec}.{js,jsx,mjs,cjs,ts,tsx,mts,cts}"
        );
        assert_eq!(
            named("web/e2e/a.spec.ts"),
            "**/*.{test,spec}.{js,jsx,mjs,cjs,ts,tsx,mts,cts}"
        );
        assert_eq!(named("pkg/a_test.go"), "**/*_test.go");
        assert_eq!(named("test_a.py"), "**/{test_*,*_test}.py");
        assert_eq!(named("pkg/a_test.py"), "**/{test_*,*_test}.py");
        assert_eq!(named("conftest.py"), "**/conftest.py");
        for path in [
            "crates/reef-testing/src/lib.rs",
            "src/latest.go",
            "src/contest.py",
            "docs/testing.md",
        ] {
            assert_eq!(paths.reason(path), None, "{path}");
        }
        for pattern in CONVENTIONS {
            crate::glob::compile(pattern).expect(pattern);
        }
    }

    /// Test 3 of R3.23: the policy's entries come before the conventions,
    /// and an entry's `except` leaves a path alone.
    #[test]
    fn policy_globs_come_first() {
        let header = CORPUS
            .split("[[independent_tests]]")
            .next()
            .expect("the corpus's header");
        let text = format!(
            "{header}[[independent_tests]]\nname = \"checks\"\ncode = [\"src/**\"]\ntests = [\"checks/**\", \"tests/**\"]\nexcept = [\"checks/fixtures/**\"]\n"
        );
        let policy = Policy::load(text.as_bytes()).expect("the policy loads");
        let paths = TestPaths::new(Some(&policy));
        assert_eq!(
            paths.reason("checks/a.rs"),
            Some(TestPathReason::Policy("checks".to_owned()))
        );
        assert_eq!(
            paths.reason("tests/a.rs"),
            Some(TestPathReason::Policy("checks".to_owned()))
        );
        assert_eq!(paths.reason("checks/fixtures/x.json"), None);
        assert_eq!(policy.independent_test_names(), ["checks"]);
        let conventions = TestPaths::new(None);
        assert_eq!(
            conventions.reason("tests/a.rs"),
            Some(TestPathReason::Convention("**/tests/**"))
        );
    }

    /// Test 4 of R3.23: every pattern of the brief's table is an assertion,
    /// and near misses are not.
    #[test]
    fn assertion_lines_by_language() {
        let rust = [
            "assert!(x);",
            "debug_assert_eq!(a, b);",
            "prop_assert!(p);",
            "insta::assert_snapshot!(x);",
            "    assert_eq!(a, b);",
            "#[should_panic]",
        ];
        for line in rust {
            assert_eq!(
                line_kind(TestLanguage::Rust, line),
                Some(LineKind::Assertion),
                "{line}"
            );
        }
        let python = [
            "assert x == 1",
            "self.assertEqual(a, b)",
            "self.fail(\"no\")",
            "with pytest.raises(ValueError):",
        ];
        for line in python {
            assert_eq!(
                line_kind(TestLanguage::Python, line),
                Some(LineKind::Assertion),
                "{line}"
            );
        }
        let javascript = [
            "expect(x).toBe(1);",
            "expect.soft(x).toBe(1);",
            "assert.equal(a, b);",
            "assert(x);",
        ];
        for line in javascript {
            assert_eq!(
                line_kind(TestLanguage::JavaScript, line),
                Some(LineKind::Assertion),
                "{line}"
            );
        }
        let go = [
            "t.Error(\"no\")",
            "t.Fatalf(\"%v\", err)",
            "assert.Equal(t, 1, n)",
            "require.NoError(t, err)",
        ];
        for line in go {
            assert_eq!(
                line_kind(TestLanguage::Go, line),
                Some(LineKind::Assertion),
                "{line}"
            );
        }
        for (language, line) in [
            (TestLanguage::Rust, "let asserted = 1;"),
            (TestLanguage::Rust, "assertion_count += 1;"),
            (TestLanguage::Python, "expected = 3"),
            (TestLanguage::Go, "t.Log(\"x\")"),
        ] {
            assert_eq!(line_kind(language, line), None, "{line}");
        }
    }

    /// Test 5 of R3.23: a commented-out assertion is no assertion, and
    /// `#[ignore]` is a skip.
    #[test]
    fn comments_are_not_assertions() {
        for (language, line) in [
            (TestLanguage::Rust, "// assert_eq!(a, b);"),
            (TestLanguage::JavaScript, "/* expect(a) */"),
            (TestLanguage::Go, "* assert!(x)"),
            (TestLanguage::Python, "# assert x"),
        ] {
            assert_eq!(line_kind(language, line), None, "{line}");
        }
        assert_eq!(
            line_kind(TestLanguage::Rust, "#[ignore]"),
            Some(LineKind::Skip)
        );
    }

    /// Test 6 of R3.23: skips and focuses, and a test whose name says skip.
    #[test]
    fn skips_and_focuses() {
        for (language, line, kind) in [
            (TestLanguage::Python, "@pytest.mark.skip", LineKind::Skip),
            (
                TestLanguage::Python,
                "@pytest.mark.skipif(sys.platform == \"win32\")",
                LineKind::Skip,
            ),
            (
                TestLanguage::Python,
                "@unittest.skipIf(True, \"no\")",
                LineKind::Skip,
            ),
            (
                TestLanguage::Python,
                "@unittest.expectedFailure",
                LineKind::Skip,
            ),
            (
                TestLanguage::Python,
                "pytest.skip(\"later\")",
                LineKind::Skip,
            ),
            (
                TestLanguage::Python,
                "self.skipTest(\"later\")",
                LineKind::Skip,
            ),
            (
                TestLanguage::JavaScript,
                "it.skip(\"x\", () => {});",
                LineKind::Skip,
            ),
            (
                TestLanguage::JavaScript,
                "test.todo(\"x\");",
                LineKind::Skip,
            ),
            (
                TestLanguage::JavaScript,
                "describe.fixme(\"x\", () => {});",
                LineKind::Skip,
            ),
            (
                TestLanguage::JavaScript,
                "xit(\"x\", () => {});",
                LineKind::Skip,
            ),
            (
                TestLanguage::JavaScript,
                "xdescribe(\"x\", () => {});",
                LineKind::Skip,
            ),
            (
                TestLanguage::JavaScript,
                "it.only(\"x\", () => {});",
                LineKind::Only,
            ),
            (
                TestLanguage::JavaScript,
                "describe.only(\"x\", () => {});",
                LineKind::Only,
            ),
            (
                TestLanguage::JavaScript,
                "fit(\"x\", () => {});",
                LineKind::Only,
            ),
            (
                TestLanguage::JavaScript,
                "fdescribe(\"x\", () => {});",
                LineKind::Only,
            ),
            (TestLanguage::Go, "t.Skip(\"later\")", LineKind::Skip),
            (TestLanguage::Go, "t.SkipNow()", LineKind::Skip),
        ] {
            assert_eq!(line_kind(language, line), Some(kind), "{line}");
        }
        assert_eq!(
            line_kind(TestLanguage::JavaScript, "it(\"skips\", () => {});"),
            None
        );
    }

    /// Test 7 of R3.23: inline tests start at the cfg line, 0-based.
    #[test]
    fn inline_tests_start_at_cfg_test() {
        let text = format!("{}#[cfg(test)]\nmod tests {{}}\n", "\n".repeat(10));
        assert_eq!(inline_tests_start(TestLanguage::Rust, &text), Some(10));
        assert_eq!(
            inline_tests_start(
                TestLanguage::Rust,
                "fn f() {}\n  #[cfg(all(test, unix))]\nmod tests {}\n"
            ),
            Some(1)
        );
        assert_eq!(
            inline_tests_start(TestLanguage::Rust, "#[cfg(testing)]\nmod tests {}\n"),
            None
        );
        assert_eq!(
            inline_tests_start(TestLanguage::Python, "#[cfg(test)]\n"),
            None
        );
    }

    /// Test 8 of R3.23: a move is matched with whitespace collapsed.
    #[test]
    fn normalized_collapses_whitespace() {
        assert_eq!(
            normalized("  assert_eq!( a,\tb );  "),
            "assert_eq!( a, b );"
        );
    }
}
