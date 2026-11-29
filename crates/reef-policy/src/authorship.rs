//! Who wrote the changes of a stack, and where code and tests share an
//! author (R3.24).
//!
//! The rule is pure over the normalized stack input: [`classify`] splits one
//! change's paths, [`shared`] says why two changes have one author, and
//! [`conflicts`] finds the pairs where one side is the judged change.

use crate::format::IndependentTests;
use crate::input::{Stack, StackChange};

/// What `[[independent_tests]] by` compares (R3.24, decision 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Authorship {
    /// A workspace provenance session.
    Workspace,
    /// A workspace session, or a declared client session.
    Session,
    /// A workspace session, a declared client session, or an agent label.
    Agent,
}

impl Authorship {
    /// The level `text` names, or `None`.
    pub(crate) fn parse(text: &str) -> Option<Authorship> {
        match text {
            "workspace" => Some(Authorship::Workspace),
            "session" => Some(Authorship::Session),
            "agent" => Some(Authorship::Agent),
            _ => None,
        }
    }
}

/// The judged change's paths, split by the rule.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Touches {
    /// The paths `code` covers and `tests` and `except` do not.
    pub(crate) code: Vec<String>,
    /// The paths `tests` covers and `except` does not.
    pub(crate) tests: Vec<String>,
}

/// Why two changes share an author.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Shared {
    /// Reef has no provenance record of the change at this stack position.
    Unrecorded(i64),
    /// They share a workspace session.
    Workspace(String),
    /// They share a declared client session.
    ClientSession(String),
    /// They share an agent label.
    Agent(String),
}

/// One conflict a rule finds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Conflict {
    /// The judged change touches code and test paths.
    Itself,
    /// Another change of the stack, at `position`, and why.
    With {
        /// Its place, from 1 at the bottom.
        position: i64,
        /// Its change id.
        change: String,
        /// Why it shares an author with the judged change.
        shared: Shared,
    },
}

/// `paths`, split into code and test paths by `rule`. A path in both lists
/// is a test path, and `except` removes a path from both.
pub(crate) fn classify(rule: &IndependentTests, paths: &[String]) -> Touches {
    let mut touches = Touches::default();
    for path in paths {
        if rule.except.matches(path) {
            continue;
        }
        if rule.tests.matches(path) {
            touches.tests.push(path.clone());
        } else if rule.code.matches(path) {
            touches.code.push(path.clone());
        }
    }
    touches
}

/// Why `a` and `b` share an author under `by`: an unrecorded change is never
/// independent, then a workspace session, a declared client session and an
/// agent label, each level including the one above it.
pub(crate) fn shared(a: &StackChange, b: &StackChange, by: Authorship) -> Option<Shared> {
    if a.records == 0 {
        return Some(Shared::Unrecorded(a.position));
    }
    if b.records == 0 {
        return Some(Shared::Unrecorded(b.position));
    }
    if let Some(value) = common(&a.sessions, &b.sessions) {
        return Some(Shared::Workspace(value));
    }
    if by == Authorship::Workspace {
        return None;
    }
    if let Some(value) = common(&a.client_sessions, &b.client_sessions) {
        return Some(Shared::ClientSession(value));
    }
    if by == Authorship::Session {
        return None;
    }
    common(&a.agents, &b.agents).map(Shared::Agent)
}

/// The smallest value both lists hold, in time linear in their lengths:
/// both are sorted and deduplicated, by [`crate::input::StackChange::of`]
/// and again by the evaluator's normalization, so a merge finds it. The
/// answer does not depend on their order.
fn common(left: &[String], right: &[String]) -> Option<String> {
    let (mut i, mut j) = (0, 0);
    while i < left.len() && j < right.len() {
        match left[i].cmp(&right[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => return Some(left[i].clone()),
        }
    }
    None
}

/// The conflicts in `stack` whose one side is the change at
/// `change_paths`, in stack order: the change touching both, and each other
/// change that touches the other kind and shares an author.
pub(crate) fn conflicts(
    rule: &IndependentTests,
    change_paths: &[String],
    stack: &Stack,
) -> Vec<Conflict> {
    let judged = classify(rule, change_paths);
    let mut found = Vec::new();
    if !judged.code.is_empty() && !judged.tests.is_empty() {
        found.push(Conflict::Itself);
    }
    let Some(here) = stack
        .changes
        .iter()
        .find(|change| change.position == stack.position)
    else {
        return found;
    };
    for member in &stack.changes {
        if member.position == stack.position {
            continue;
        }
        let cut = usize::try_from(member.paths_total).is_ok_and(|total| total > member.paths.len());
        // A member whose paths the input cut may touch either kind.
        let touches = if cut {
            Touches {
                code: member.paths.clone(),
                tests: member.paths.clone(),
            }
        } else {
            classify(rule, &member.paths)
        };
        let pairs = (!judged.code.is_empty() && !touches.tests.is_empty())
            || (!judged.tests.is_empty() && !touches.code.is_empty());
        if !pairs {
            continue;
        }
        if let Some(shared) = shared(here, member, rule.by) {
            found.push(Conflict::With {
                position: member.position,
                change: member.id.clone(),
                shared,
            });
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::glob::Patterns;

    fn rule(code: &[&str], tests: &[&str], except: &[&str]) -> IndependentTests {
        IndependentTests {
            name: "core".to_owned(),
            code: Patterns::new(code.iter().copied()).unwrap(),
            tests: Patterns::new(tests.iter().copied()).unwrap(),
            except: Patterns::new(except.iter().copied()).unwrap(),
            by: Authorship::Session,
            signoff: None,
            when: None,
            message: String::new(),
        }
    }

    fn paths(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn classify_puts_shared_paths_in_tests() {
        let rule = rule(
            &["src/**", "tests/**"],
            &["tests/**", "crates/*/tests/**"],
            &["**/*.md"],
        );
        let input_paths = paths(&[
            "src/a.rs",
            "src/old.rs",
            "src/new.rs",
            "tests/a.rs",
            "crates/x/tests/b.rs",
            "docs/a.md",
        ]);
        let touches = classify(&rule, &input_paths);
        assert_eq!(touches.code, ["src/a.rs", "src/old.rs", "src/new.rs"]);
        assert_eq!(
            touches.tests,
            ["tests/a.rs", "crates/x/tests/b.rs"],
            "a path in both lists is a test path"
        );
        assert!(
            !touches.tests.iter().any(|path| path == "docs/a.md"),
            "except removes from both"
        );
    }

    fn change(records: i64, position: i64) -> StackChange {
        StackChange {
            id: format!("c{position}"),
            position,
            records,
            ..StackChange::default()
        }
    }

    #[test]
    fn shared_table() {
        let same_workspace = |by| {
            let mut a = change(1, 1);
            a.sessions = vec!["ses_1".to_owned()];
            let mut b = change(1, 2);
            b.sessions = vec!["ses_1".to_owned()];
            b.client_sessions = vec!["other".to_owned()];
            shared(&a, &b, by)
        };
        assert_eq!(
            same_workspace(Authorship::Workspace),
            Some(Shared::Workspace("ses_1".to_owned()))
        );

        let same_client = |by| {
            let mut a = change(1, 1);
            a.sessions = vec!["ses_1".to_owned()];
            a.client_sessions = vec!["client".to_owned()];
            let mut b = change(1, 2);
            b.sessions = vec!["ses_2".to_owned()];
            b.client_sessions = vec!["client".to_owned()];
            shared(&a, &b, by)
        };
        assert_eq!(same_client(Authorship::Workspace), None);
        assert_eq!(
            same_client(Authorship::Session),
            Some(Shared::ClientSession("client".to_owned()))
        );

        let same_agent = |by| {
            let mut a = change(1, 1);
            a.sessions = vec!["ses_1".to_owned()];
            a.client_sessions = vec!["one".to_owned()];
            a.agents = vec!["agent".to_owned()];
            let mut b = change(1, 2);
            b.sessions = vec!["ses_2".to_owned()];
            b.client_sessions = vec!["two".to_owned()];
            b.agents = vec!["agent".to_owned()];
            shared(&a, &b, by)
        };
        assert_eq!(same_agent(Authorship::Workspace), None);
        assert_eq!(same_agent(Authorship::Session), None);
        assert_eq!(
            same_agent(Authorship::Agent),
            Some(Shared::Agent("agent".to_owned()))
        );

        let nothing = |by| {
            let mut a = change(1, 1);
            a.sessions = vec!["ses_1".to_owned()];
            a.client_sessions = vec!["one".to_owned()];
            a.agents = vec!["a".to_owned()];
            let mut b = change(1, 2);
            b.sessions = vec!["ses_2".to_owned()];
            b.client_sessions = vec!["two".to_owned()];
            b.agents = vec!["b".to_owned()];
            shared(&a, &b, by)
        };
        for by in [
            Authorship::Workspace,
            Authorship::Session,
            Authorship::Agent,
        ] {
            assert_eq!(nothing(by), None);
        }

        let mut unrecorded = change(0, 1);
        unrecorded.sessions = vec!["ses_1".to_owned()];
        let mut recorded = change(1, 2);
        recorded.sessions = vec!["ses_1".to_owned()];
        for by in [
            Authorship::Workspace,
            Authorship::Session,
            Authorship::Agent,
        ] {
            assert_eq!(
                shared(&unrecorded, &recorded, by),
                Some(Shared::Unrecorded(1)),
                "a change with no record is never independent"
            );
            assert_eq!(
                shared(&recorded, &unrecorded, by),
                Some(Shared::Unrecorded(1))
            );
        }
    }

    #[test]
    fn common_finds_the_smallest_shared_value_in_long_lists() {
        let left: Vec<String> = (0..10_000).map(|n| format!("v{n:05}")).collect();
        let right: Vec<String> = (9_000..19_000).map(|n| format!("v{n:05}")).collect();
        assert_eq!(common(&left, &right), Some("v09000".to_owned()));
        assert_eq!(common(&left, &left), Some("v00000".to_owned()));
        let disjoint: Vec<String> = (20_000..30_000).map(|n| format!("v{n:05}")).collect();
        assert_eq!(common(&left, &disjoint), None);
    }
}
