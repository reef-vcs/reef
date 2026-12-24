//! `reef revert` (R3.47, `docs/landing.md`): one new change on a
//! destination's head that takes landed commits out, proposed for it with
//! `--propose`; it lands as any change does.

use std::fmt::Write as _;
use std::io::{self, Write};

use reef_api::error as reason;
use reef_api::v1::{GetChangeRequest, RevertChangeRequest};
use reef_client::json::Reverted;
use reef_error::Advice;
use reef_error::id_prefix::{IdPrefix, id_prefixes};

use super::advice::AdviceCtx;
use super::changes::short;
use super::out::TextRender;
use super::proposal::{ActorArg, declared_actor};
use super::scope::{self, ScopeArgs};
use super::{CliError, Ctx};

/// `reef revert`.
#[derive(Debug, clap::Args)]
pub(crate) struct RevertArgs {
    /// The commits to take out, by revision (a commit id or prefix, a
    /// change id, `main~1`): 1 to 32 on the destination's first-parent
    /// history, reverted newest first.
    #[arg(value_name = "COMMIT", required = true)]
    commits: Vec<String>,
    /// The local bookmark they landed on [default: trunk's].
    #[arg(long, value_name = "BOOKMARK")]
    to: Option<String>,
    /// Refuse unless the destination is still at this commit (a full id)
    /// [default: its head, read first].
    #[arg(long, value_name = "ID")]
    expected_head: Option<String>,
    /// Propose the revert for the destination in the same operation.
    #[arg(long)]
    propose: bool,
    /// The proposal's reason.
    #[arg(
        short = 'm',
        long = "message",
        value_name = "REASON",
        requires = "propose"
    )]
    reason: Option<String>,
    /// Who asks [default: an agent under a coding agent's harness, else as
    /// the daemon reads the caller].
    #[arg(long, value_enum)]
    actor: Option<ActorArg>,
    #[command(flatten)]
    scope: ScopeArgs,
}

/// `reef revert`.
pub(crate) async fn revert(ctx: &Ctx, args: RevertArgs) -> Result<(), CliError> {
    let scope = scope::resolve(ctx, &args.scope).await?;
    let advice = AdviceCtx::new(&scope);
    let destination = args.to.clone().unwrap_or_default();
    let read = |revision: String| async {
        ctx.call(ctx.client.get_change(GetChangeRequest {
            repo: scope.repo_id.clone(),
            workspace: scope.workspace_id(),
            revision,
            skip_snapshot: true,
            ..GetChangeRequest::default()
        }))
        .await
        .map(|read| read.change.unwrap_or_default())
    };
    let commit_of = |revision: String| async {
        read(revision)
            .await
            .map_err(|error| advice.refine(error))
            .map(|change| change.commit_id)
    };
    let head = match args.expected_head {
        Some(head) => head,
        None if destination.is_empty() => commit_of("trunk()".to_owned()).await?,
        None => commit_of(destination.clone()).await?,
    };
    let mut commits = Vec::with_capacity(args.commits.len());
    for revision in &args.commits {
        // A full commit id is sent as it is: as a revision, a bookmark or
        // tag of that name would win over it.
        if is_full_id(revision) {
            commits.push(revision.clone());
            continue;
        }
        let named = Box::pin(commit_of(revision.clone())).await?;
        // A bookmark or tag named like an id prefix wins over it as a
        // revision: refuse rather than revert what the name points at. The
        // resolver reads commit prefixes in hex and change prefixes in
        // either alphabet, either case, with an optional /<n> offset.
        for form in id_prefixes(revision) {
            let change = matches!(form, IdPrefix::Change(_));
            let (revset, offset) = match form {
                IdPrefix::Commit(hex) => (format!("commit_id({hex})"), None),
                IdPrefix::Change(prefix) => {
                    (format!("change_id({})", prefix.reverse), prefix.offset)
                }
            };
            let resolved = Box::pin(read(revset)).await.map(|change| change.commit_id);
            if let Some(refusal) = prefix_refusal(resolved, revision, &named, offset, change) {
                return Err(refusal);
            }
        }
        commits.push(named);
    }
    let response = Box::pin(ctx.call(ctx.client.revert_change(RevertChangeRequest {
        repo: scope.repo_id.clone(),
        destination: destination.clone(),
        expected_destination_commit: head,
        commits: commits.clone(),
        propose: args.propose,
        actor: declared_actor(args.actor, ctx.agent.is_some()).into(),
        reason: args.reason.unwrap_or_default(),
        presence: None,
        challenge: Vec::new(),
    })))
    .await
    .map_err(|error| conflicted(&advice, error, &destination, &commits))?;
    let reverted = Reverted::from(&response);
    let mut text = line(&reverted);
    if !ctx.out.is_json() {
        for commit in &reverted.reverted_commit_ids {
            let subject = Box::pin(read(format!("commit_id({commit})")))
                .await
                .map(|change| change.description)
                .unwrap_or_default();
            let _ = write!(text, "\n  {} {}", short(commit), subject_of(&subject));
        }
    }
    ctx.out.done(&reverted, &text)
}

/// `error`'s daemon refusal, when it is one.
fn rpc(error: &CliError) -> Option<&reef_client::ClientError> {
    match error {
        CliError::Daemon(daemon) => Some(daemon),
        _ => None,
    }
}

/// The refusal for one id-prefix form: `resolved` is the commit `commit_id`
/// or `change_id` named. A form that names nothing, or an offset that does
/// not name the change's first commit, passes, as does a daemon error other
/// than the two ambiguities.
fn prefix_refusal(
    resolved: Result<String, CliError>,
    revision: &str,
    named: &str,
    offset: Option<usize>,
    change: bool,
) -> Option<CliError> {
    match resolved {
        Ok(prefixed) if offset.is_none_or(|offset| offset == 0) => (prefixed != named)
            .then(|| CliError::Usage(ambiguous(revision, named, &prefixed, change))),
        Ok(_) => None,
        Err(error) => {
            let daemon = rpc(&error)?;
            match daemon.reason() {
                reason::AMBIGUOUS_ID_PREFIX => {
                    Some(CliError::Usage(several(revision, named, change)))
                }
                reason::AMBIGUOUS_REVISION => {
                    let by_offset = offset.and_then(|offset| {
                        daemon
                            .metadata()
                            .get("commit_ids")
                            .and_then(|ids| ids.split(',').nth(offset))
                            .map(str::to_owned)
                    });
                    match by_offset {
                        Some(commit) if commit == named => None,
                        Some(commit) => {
                            Some(CliError::Usage(ambiguous(revision, named, &commit, change)))
                        }
                        None => Some(CliError::Usage(divergent(revision, named))),
                    }
                }
                _ => None,
            }
        }
    }
}

/// The refusal for a revision that names one commit as a bookmark or tag
/// and another as a commit id or change id prefix.
fn ambiguous(revision: &str, named: &str, prefixed: &str, change: bool) -> String {
    let prefix = if change { "change" } else { "commit" };
    format!(
        "{revision} names two commits: a bookmark or tag of that name points at {}, and it is a prefix of {prefix} {}; name the commit to revert by its full id",
        short(named),
        short(prefixed)
    )
}

/// The refusal for a revision that names a commit as a bookmark or tag
/// and is also a prefix of several commits or changes.
fn several(revision: &str, named: &str, change: bool) -> String {
    let prefixes = if change { "changes" } else { "commits" };
    format!(
        "{revision} names two commits or more: a bookmark or tag of that name points at {}, and it is a prefix of several {prefixes}; name the commit to revert by its full id",
        short(named)
    )
}

/// The refusal for a revision that names a commit as a bookmark or tag and
/// a divergent change with several commits as its id prefix.
fn divergent(revision: &str, named: &str) -> String {
    format!(
        "{revision} names two commits or more: a bookmark or tag of that name points at {}, and it is a prefix of a divergent change, one change with several commits; name the commit to revert by its full id",
        short(named)
    )
}

/// A description's first line, or `(no description)`.
fn subject_of(description: &str) -> &str {
    match description.lines().next().map(str::trim_end) {
        Some(line) if !line.is_empty() => line,
        _ => "(no description)",
    }
}

/// A full commit id in lowercase hex: SHA-1's 40 digits or SHA-256's 64.
fn is_full_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64)
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A revert that conflicts: the daemon's hint, and `next` a workspace on
/// the destination where it can be done by hand and resolved.
fn conflicted(
    advice: &AdviceCtx,
    error: CliError,
    destination: &str,
    commits: &[String],
) -> CliError {
    let CliError::Daemon(daemon) = error else {
        return advice.refine(error);
    };
    if daemon.reason() != reason::REVERT_CONFLICTED {
        return advice.refine(CliError::Daemon(daemon));
    }
    let hint = daemon
        .advice()
        .map(|advice| advice.hint)
        .filter(|hint| !hint.is_empty())
        .unwrap_or_else(|| "The revert conflicts.".to_owned());
    let bookmark = if destination.is_empty() {
        "trunk()"
    } else {
        destination
    };
    let first = commits
        .first()
        .map(|commit| short(commit))
        .unwrap_or_default();
    CliError::Advised {
        error: Box::new(daemon),
        advice: Advice {
            hint,
            next: vec![
                "reef".to_owned(),
                "ws".to_owned(),
                "create".to_owned(),
                "--new-on".to_owned(),
                bookmark.to_owned(),
                "--purpose".to_owned(),
                format!("revert {first}"),
            ],
        },
    }
}

/// The text line: `Reverted <n> commits as <change>, proposed for <bookmark>.`
fn line(reverted: &Reverted) -> String {
    let count = reverted.reverted_commit_ids.len();
    let commits = if count == 1 { "commit" } else { "commits" };
    let change = short(&reverted.change.change_id_reverse_hex);
    match &reverted.transition {
        Some(transition) => format!(
            "Reverted {count} {commits} as {change}, proposed for {}.",
            transition.destination.as_deref().unwrap_or_default()
        ),
        None => format!(
            "Reverted {count} {commits} as {change}; propose it with `reef propose {change}`."
        ),
    }
}

impl TextRender for Reverted {
    fn render(&self, w: &mut dyn Write) -> io::Result<()> {
        writeln!(w, "{}", line(self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reverted(count: usize, destination: Option<&str>) -> Reverted {
        let mut response = reef_api::v1::RevertChangeResponse {
            change: Some(reef_api::v1::Change {
                change_id: "0123456789abcdef0123456789abcdef".to_owned(),
                commit_id: "ab".repeat(20),
                ..reef_api::v1::Change::default()
            }),
            reverted_commit_ids: vec!["cd".repeat(20); count],
            ..reef_api::v1::RevertChangeResponse::default()
        };
        response.transition = destination.map(|destination| reef_api::v1::ChangeTransition {
            destination: destination.to_owned(),
            ..reef_api::v1::ChangeTransition::default()
        });
        Reverted::from(&response)
    }

    // R3.47 test 47.
    #[test]
    fn the_text_line_names_the_change_and_its_proposal() {
        assert_eq!(
            line(&reverted(1, Some("main"))),
            "Reverted 1 commit as zyxwvutsrqpo, proposed for main."
        );
        assert_eq!(
            line(&reverted(2, None)),
            "Reverted 2 commits as zyxwvutsrqpo; propose it with `reef propose zyxwvutsrqpo`."
        );
    }

    // Review of #475, F4: a bookmark named like a prefix is refused, naming
    // both commits.
    #[test]
    fn a_name_and_a_prefix_of_two_commits_is_refused() {
        let refused = ambiguous("336e084291b7", &"ab".repeat(20), &"33".repeat(20), false);
        assert_eq!(
            refused,
            "336e084291b7 names two commits: a bookmark or tag of that name points at abababababab, and it is a prefix of commit 333333333333; name the commit to revert by its full id"
        );
        let refused = ambiguous("kpqx", &"ab".repeat(20), &"cd".repeat(20), true);
        assert_eq!(
            refused,
            "kpqx names two commits: a bookmark or tag of that name points at abababababab, and it is a prefix of change cdcdcdcdcdcd; name the commit to revert by its full id"
        );
        assert!(!is_full_id(&"AB".repeat(20)));
        assert!(
            several("336e", &"ab".repeat(20), false).starts_with("336e names two commits or more"),
            "{}",
            several("336e", &"ab".repeat(20), false)
        );
        assert_eq!(
            several("kpqx", &"ab".repeat(20), true),
            "kpqx names two commits or more: a bookmark or tag of that name points at abababababab, and it is a prefix of several changes; name the commit to revert by its full id"
        );
        assert_eq!(
            divergent("kpqx", &"ab".repeat(20)),
            "kpqx names two commits or more: a bookmark or tag of that name points at abababababab, and it is a prefix of a divergent change, one change with several commits; name the commit to revert by its full id"
        );
        assert_eq!(subject_of("Fix the parser\n\nBody"), "Fix the parser");
        assert_eq!(subject_of(""), "(no description)");
    }

    #[test]
    fn a_divergent_change_prefix_is_refused_as_divergent() {
        let named = "ab".repeat(20);
        let detail = |reason_name: &str, metadata: &[(&str, &str)]| {
            let detail = reef_api::v1::ErrorDetail {
                kind: reef_client::error::proto_kind(reef_error::ErrorKind::InvalidArgument).into(),
                reason: reason_name.to_owned(),
                chain: vec!["refused".to_owned()],
                hint: String::new(),
                next: Vec::new(),
                metadata: metadata
                    .iter()
                    .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                    .collect(),
            };
            CliError::Daemon(reef_client::ClientError::from(reef_api::error::status(
                reef_client::error::code_of(reef_error::ErrorKind::InvalidArgument),
                "refused".to_owned(),
                &detail,
            )))
        };
        let error = prefix_refusal(
            Err(detail(reason::AMBIGUOUS_REVISION, &[])),
            "kpqx",
            &named,
            None,
            true,
        )
        .unwrap();
        assert_eq!(error.to_string(), divergent("kpqx", &named));
        assert!(error.to_string().contains("divergent change"));

        let second = "ef".repeat(20);
        let commits = format!("{},{}", "cd".repeat(20), second);
        let offset = [("commit_ids", commits.as_str())];
        let refused = prefix_refusal(
            Err(detail(reason::AMBIGUOUS_REVISION, &offset)),
            "kpqx/1",
            &named,
            Some(1),
            true,
        )
        .unwrap();
        assert_eq!(
            refused.to_string(),
            ambiguous("kpqx/1", &named, &second, true)
        );
        assert!(
            prefix_refusal(
                Err(detail(reason::AMBIGUOUS_REVISION, &offset)),
                "kpqx/1",
                &second,
                Some(1),
                true,
            )
            .is_none()
        );

        let several_error = prefix_refusal(
            Err(detail(reason::AMBIGUOUS_ID_PREFIX, &[])),
            "kpqx",
            &named,
            None,
            true,
        )
        .unwrap();
        assert_eq!(several_error.to_string(), several("kpqx", &named, true));
        assert!(
            prefix_refusal(
                Err(detail(reason::REVISION_NOT_FOUND, &[])),
                "trunk",
                &named,
                None,
                true,
            )
            .is_none(),
            "other daemon errors still pass, unchanged before this PR"
        );
    }

    #[test]
    fn only_a_full_id_is_sent_unresolved() {
        assert!(is_full_id(&"ab".repeat(20)));
        assert!(is_full_id(&"0f".repeat(32)));
        for revision in ["main~1", "abcdef012345", &"AB".repeat(20), &"ab".repeat(21)] {
            assert!(!is_full_id(revision), "{revision}");
        }
    }

    // R3.47 test 47: a conflicted revert's next is a workspace on the
    // destination, where it can be done by hand.
    #[test]
    fn a_conflicted_revert_names_a_workspace() {
        let refused = |reason_name: &str| {
            let detail = reef_api::v1::ErrorDetail {
                kind: reef_client::error::proto_kind(reef_error::ErrorKind::Conflict).into(),
                reason: reason_name.to_owned(),
                chain: vec!["refused".to_owned()],
                hint: "Later changes edited the same lines.".to_owned(),
                next: Vec::new(),
                metadata: std::collections::BTreeMap::new(),
            };
            CliError::Daemon(reef_client::ClientError::from(reef_api::error::status(
                reef_client::error::code_of(reef_error::ErrorKind::Conflict),
                "refused".to_owned(),
                &detail,
            )))
        };
        let commit = "cd".repeat(20);
        let error = conflicted(
            &AdviceCtx::unscoped(),
            refused(reason::REVERT_CONFLICTED),
            "main",
            std::slice::from_ref(&commit),
        );
        let advice = error.advice().unwrap();
        assert_eq!(advice.hint, "Later changes edited the same lines.");
        assert_eq!(
            advice.next,
            [
                "reef",
                "ws",
                "create",
                "--new-on",
                "main",
                "--purpose",
                "revert cdcdcdcdcdcd"
            ]
        );
        let other = conflicted(
            &AdviceCtx::unscoped(),
            refused(reason::REVERT_EMPTY),
            "main",
            std::slice::from_ref(&commit),
        );
        assert!(other.advice().is_none_or(|advice| advice.next.is_empty()));
    }
}
