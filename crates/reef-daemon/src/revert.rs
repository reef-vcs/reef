//! Reverting landed work (R3.47, ADR 0107): the daemon's side of
//! `reef_lib::jj::revert`. The change is a [`crate::workspace::Write::Revert`],
//! proposed in the same operation by `crate::lifecycle::revert`; this
//! module holds the description it gets, and each refusal's reason and
//! hint.

use reef_lib::jj::revert::RevertError;

use crate::error::{Advice, Advise};

/// The longest subject a revert's description quotes, in bytes.
const MAX_SUBJECT_BYTES: usize = 200;

/// One commit a revert takes out, as its description names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reverted {
    /// The commit, full hex.
    pub commit: String,
    /// Its change, hex.
    pub change: String,
    /// Its description.
    pub description: String,
    /// The Reef landing that landed this commit, with that landing's
    /// operation; `None` for a commit that reached the destination outside
    /// Reef.
    pub landing: Option<(String, Option<String>)>,
    /// How many changes that landing's operation landed: its group; 0 when
    /// not known.
    pub group: usize,
}

/// A revert's description, `commits` newest first: git's `Revert "…"` and
/// `This reverts commit …` lines, which git tools read, and the change and
/// landing of each. No `Reef-` trailer: a destination that summarizes its
/// landed descriptions (R3.16) normalizes trailers.
pub fn description(commits: &[Reverted]) -> String {
    let paragraph = |commit: &Reverted| {
        let landed = match &commit.landing {
            Some((landing, _)) => format!("Change {}, landed by Reef as {landing}.", commit.change),
            None => format!("Change {}.", commit.change),
        };
        format!("This reverts commit {}.\n{landed}\n", commit.commit)
    };
    match commits {
        [one] => format!(
            "Revert \"{}\"\n\n{}",
            subject(&one.description),
            paragraph(one)
        ),
        all => {
            let operations: Vec<Option<&String>> = all
                .iter()
                .map(|commit| commit.landing.as_ref().and_then(|(_, op)| op.as_ref()))
                .collect();
            let together = operations
                .first()
                .copied()
                .flatten()
                .is_some_and(|first| operations.iter().all(|op| *op == Some(first)));
            let group = all.iter().map(|commit| commit.group).max().unwrap_or(0);
            let mut text = if together && group > all.len() {
                format!("Revert {} of {group} changes landed together\n", all.len())
            } else if together {
                format!("Revert {} changes landed together\n", all.len())
            } else {
                format!("Revert {} commits\n", all.len())
            };
            for commit in all {
                text.push('\n');
                text.push_str("Revert \"");
                text.push_str(subject(&commit.description));
                text.push_str("\"\n");
                text.push_str(&paragraph(commit));
            }
            text
        }
    }
}

/// A description's first line, cut at [`MAX_SUBJECT_BYTES`] on a character
/// boundary; `(no description)` for none.
fn subject(description: &str) -> &str {
    let line = description.lines().next().unwrap_or_default().trim_end();
    if line.is_empty() {
        return "(no description)";
    }
    let mut end = line.len().min(MAX_SUBJECT_BYTES);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    &line[..end]
}

/// `error`'s reason and metadata, as `crate::error` reports them; `None`
/// for a failure the source chain names.
pub(crate) fn reason(error: &RevertError) -> Option<(&'static str, Vec<(&'static str, String)>)> {
    use reef_api::error as reason;
    Some(match error {
        RevertError::NoCommits => (reason::REVISION_REQUIRED, Vec::new()),
        RevertError::TooMany(count) => (
            reason::RANGE_TOO_LARGE,
            vec![
                ("count", count.to_string()),
                ("max", reef_lib::jj::revert::MAX_COMMITS.to_string()),
            ],
        ),
        RevertError::InvalidCommit(commit) => (
            reason::INVALID_COMMIT_ID,
            vec![("commit_id", commit.clone())],
        ),
        RevertError::Destination(destination) => (
            reason::INVALID_DESTINATION,
            vec![("destination", destination.clone())],
        ),
        RevertError::NoDestination => (reason::NO_DESTINATION, Vec::new()),
        RevertError::Moved { expected, head } => (
            reason::EXPECTED_COMMIT_MISMATCH,
            vec![
                ("expected_commit_id", expected.to_string()),
                ("commit_id", head.to_string()),
            ],
        ),
        RevertError::NotOnDestination { commit, .. } => (
            reason::NOT_ON_DESTINATION,
            vec![("commit_id", commit.to_string())],
        ),
        RevertError::Conflicted { paths, total } => (
            reason::REVERT_CONFLICTED,
            vec![
                ("paths", paths.join("\n")),
                ("path_count", total.to_string()),
            ],
        ),
        RevertError::Empty => (reason::REVERT_EMPTY, Vec::new()),
        _ => return None,
    })
}

impl Advise for RevertError {
    fn advice(&self) -> Option<Advice> {
        match self {
            Self::NoCommits | Self::InvalidCommit(_) => Some(Advice::hint(
                "Name each commit to revert once, by its full id: `reef show <rev> -o json` prints it, and `reef revert` resolves a revision to one.",
            )),
            Self::TooMany(_) => Some(Advice::hint(
                "A revert takes at most 32 commits; revert the rest in another one.",
            )),
            Self::Destination(_) => Some(Advice::hint(
                "Name a local bookmark the commits landed on with `--to`; a remote bookmark (`main@origin`) is not a destination.",
            )),
            Self::NoDestination => Some(Advice::hint(
                "The repository has no trunk() bookmark (`main`, `master` or `trunk`); name the destination with `--to`.",
            )),
            Self::Moved { head, .. } => Some(Advice::hint(format!(
                "The destination moved to {head} since it was read; read it again and revert at that head."
            ))),
            Self::NotOnDestination {
                walked_out: true, ..
            } => Some(Advice::hint(
                "The commit is older than the newest 10,000 on the destination; revert it in a workspace with jj instead.",
            )),
            Self::NotOnDestination { .. } => Some(Advice::hint(
                "Revert only commits on the destination's first-parent history, as the landed history lists them.",
            )),
            Self::Conflicted { .. } => Some(Advice::hint(
                "Later changes edited the same lines. Revert it in a workspace, where the conflict can be resolved: `jj revert -r <commit> --onto @`.",
            )),
            Self::Empty => Some(Advice::hint(
                "The destination no longer has these edits; there is nothing to revert.",
            )),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(n: char, description: &str, landing: Option<(&str, Option<&str>)>) -> Reverted {
        Reverted {
            commit: n.to_string().repeat(40),
            change: n.to_string().repeat(32),
            description: description.to_owned(),
            landing: landing.map(|(id, op)| (id.to_owned(), op.map(str::to_owned))),
            group: 0,
        }
    }

    // R3.47 test 41.
    #[test]
    fn a_reef_landing_and_an_outside_commit() {
        let landed = commit(
            'a',
            "Parse the config\n\nBody.\n",
            Some(("lnd_1", Some("op1"))),
        );
        assert_eq!(
            description(&[landed]),
            format!(
                "Revert \"Parse the config\"\n\nThis reverts commit {}.\nChange {}, landed by Reef as lnd_1.\n",
                "a".repeat(40),
                "a".repeat(32)
            )
        );
        let outside = commit('b', "Merge pull request #7", None);
        assert_eq!(
            description(&[outside]),
            format!(
                "Revert \"Merge pull request #7\"\n\nThis reverts commit {}.\nChange {}.\n",
                "b".repeat(40),
                "b".repeat(32)
            )
        );
    }

    #[test]
    fn several_commits_name_each_newest_first() {
        let together = [
            commit('b', "Two", Some(("lnd_2", Some("op9")))),
            commit('a', "One", Some(("lnd_1", Some("op9")))),
        ];
        let text = description(&together);
        assert!(
            text.starts_with("Revert 2 changes landed together\n\nRevert \"Two\"\n"),
            "{text}"
        );
        let two = text.find(&"b".repeat(40)).unwrap();
        let one = text.find(&"a".repeat(40)).unwrap();
        assert!(two < one, "newest first: {text}");
        assert!(text.contains("landed by Reef as lnd_1."));
        let part = together
            .clone()
            .map(|commit| Reverted { group: 3, ..commit });
        assert!(
            description(&part).starts_with("Revert 2 of 3 changes landed together\n\n"),
            "{}",
            description(&part)
        );
        let whole = together
            .clone()
            .map(|commit| Reverted { group: 2, ..commit });
        assert!(description(&whole).starts_with("Revert 2 changes landed together\n\n"));

        let apart = [
            commit('b', "Two", Some(("lnd_2", Some("op2")))),
            commit('a', "One", Some(("lnd_1", Some("op1")))),
        ];
        assert!(description(&apart).starts_with("Revert 2 commits\n\n"));
        let mixed = [
            commit('b', "Two", Some(("lnd_2", Some("op2")))),
            commit('a', "One", None),
        ];
        assert!(description(&mixed).starts_with("Revert 2 commits\n\n"));
        let unrecorded = [
            commit('b', "Two", Some(("lnd_2", None))),
            commit('a', "One", Some(("lnd_1", None))),
        ];
        assert!(description(&unrecorded).starts_with("Revert 2 commits\n\n"));
    }

    #[test]
    fn subjects_are_one_line_cut_on_a_character() {
        assert_eq!(subject("first\nsecond"), "first");
        assert_eq!(subject(""), "(no description)");
        assert_eq!(subject("\nbody"), "(no description)");
        let long = "é".repeat(150);
        let cut = subject(&long);
        assert!(cut.len() <= MAX_SUBJECT_BYTES && cut.len() >= MAX_SUBJECT_BYTES - 1);
        assert!(long.starts_with(cut));
        assert_eq!(subject(&"x".repeat(300)).len(), MAX_SUBJECT_BYTES);
    }
}
