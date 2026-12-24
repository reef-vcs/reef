//! The CLI's advice for the API's error reasons (R2.27, ADR 0034). The
//! daemon's hints are in the API's words and, for these reasons, carry no
//! `next`: it cannot know which command sent the request. The CLI does, so
//! it replaces the hint and builds the `next` from known values: the scope,
//! the command's own arguments, and the error's metadata. An error that
//! already carries the daemon's `next` keeps it, and a reason not in the
//! table keeps the daemon's advice.

use std::collections::BTreeMap;

use reef_api::error as reason;
use reef_client::ClientError;
use reef_error::Advice;

use super::CliError;
use super::scope::{PATH_HINT, Scope};

/// Change ids in hints, by their reverse hex; commits by hex.
const ID_WIDTH: usize = 12;

/// What the advice for one command's errors may use.
#[derive(Clone, Debug)]
pub(crate) struct AdviceCtx {
    /// The scope the command resolved.
    pub(crate) scope: Scope,
    /// The revision the command named, for `--expected-commit`'s `reef show`.
    pub(crate) revision: Option<String>,
    /// Whether the command was given an operation (`--at-op`, `undo`, `op
    /// show`): a missing one is then the caller's, not a page's.
    pub(crate) operation_given: bool,
    /// Whether the command snapshots first and takes `--no-snapshot`.
    pub(crate) snapshots_first: bool,
    /// The process's arguments with `reef` first, for "run it again".
    pub(crate) argv: Vec<String>,
}

impl AdviceCtx {
    /// For a command run in `scope`.
    pub(crate) fn new(scope: &Scope) -> Self {
        Self {
            scope: scope.clone(),
            revision: None,
            operation_given: false,
            snapshots_first: false,
            argv: own_argv(),
        }
    }

    /// For a command with no repository scope (`reef identity`): its
    /// advice names no `--repo` or `--workspace`.
    pub(crate) fn unscoped() -> Self {
        Self::new(&Scope {
            repo_id: String::new(),
            workspace: None,
            dir: std::path::PathBuf::new(),
            from_flags: false,
        })
    }

    /// `error` with the CLI's advice when the table has some for its reason.
    pub(crate) fn refine(&self, error: CliError) -> CliError {
        let CliError::Daemon(error) = error else {
            return error;
        };
        let daemon = error.advice();
        // The `IMMUTABLE_REVISION` row rebuilds the daemon's `next` with the
        // scope's `--repo`, so it runs from outside the checkout (#564).
        if error.reason() != reason::IMMUTABLE_REVISION
            && daemon
                .as_ref()
                .is_some_and(|advice| !advice.next.is_empty())
        {
            return CliError::Daemon(error);
        }
        match self.advice(&error, daemon) {
            Some(advice) => CliError::Advised {
                error: Box::new(error),
                advice,
            },
            None => CliError::Daemon(error),
        }
    }

    #[expect(clippy::too_many_lines, reason = "one row per reason")]
    fn advice(&self, error: &ClientError, daemon: Option<Advice>) -> Option<Advice> {
        let meta = error.metadata();
        let get = |key: &str| meta.get(key).map(String::as_str).unwrap_or_default();
        let daemon_hint = daemon.map(|advice| advice.hint).unwrap_or_default();
        let advice = match error.reason() {
            reason::WORKSPACE_REQUIRED => Advice::hint(
                "`@` is a workspace's change: run this inside a workspace, pass --workspace, or name a revision.",
            ),
            reason::INVALID_REVSET => Advice::hint(
                "Revisions are jj revsets: a change or commit id prefix, a bookmark, `@`, `trunk()`, `x::y`; quote them for the shell.",
            ),
            reason::AMBIGUOUS_ID_PREFIX => {
                Advice::hint("That prefix matches several ids; use more characters.")
            }
            reason::AMBIGUOUS_REVISION if !get("revision").is_empty() => Advice {
                hint: or(daemon_hint, "That revision names several commits; name one."),
                next: self.scoped(&["log", "-r", &every_commit(get("revision"), get("commit_ids"))]),
            },
            reason::REVISION_NOT_FOUND => Advice {
                hint: or(
                    daemon_hint,
                    "No such revision; `reef log` lists the changes in view.",
                ),
                next: self.scoped(&["log"]),
            },
            reason::REVISION_REQUIRED => {
                Advice::hint("Name a revision; `@` is the workspace's change.")
            }
            reason::WORKING_COPY_NOT_FOUND => Advice::hint(
                "The workspace had no working copy at that operation; name a revision instead of `@`.",
            ),
            reason::INVALID_OPERATION_ID | reason::AMBIGUOUS_OPERATION_ID => Advice {
                hint: "Name an operation by id or a unique prefix of lowercase hex; `reef op log` lists them.".to_owned(),
                next: self.op_log(),
            },
            reason::OPERATION_NOT_FOUND if self.operation_given => Advice {
                hint: "No such operation; `reef op log` lists them.".to_owned(),
                next: self.op_log(),
            },
            reason::OPERATION_NOT_FOUND | reason::INVALID_PAGE_TOKEN => Advice {
                hint: "The operation log changed while the pages were read; run the command again."
                    .to_owned(),
                next: self.argv.clone(),
            },
            reason::INVALID_PATH => Advice::hint(PATH_HINT),
            reason::INVALID_COMMIT_ID => Advice {
                hint: "--expected-commit takes a full commit id; `reef show` prints it.".to_owned(),
                next: self.scoped(&["show", self.revision.as_deref().unwrap_or("@")]),
            },
            reason::INVALID_DESCRIPTION => Advice::hint("A description may not contain a NUL byte."),
            reason::EXPECTED_COMMIT_MISMATCH if !get("commit_id").is_empty() => Advice {
                hint: format!(
                    "The revision now names {}; check it, then retry with --expected-commit {}.",
                    get("commit_id"),
                    get("commit_id")
                ),
                next: self.scoped(&["show", get("commit_id")]),
            },
            reason::IMMUTABLE_REVISION => {
                let head = get("head");
                Advice {
                    hint: or(
                        daemon_hint,
                        "Trunk and tags are immutable; describe or abandon a change on top of them.",
                    ),
                    next: if is_bookmark_head(head) {
                        [
                            "reef",
                            "ws",
                            "create",
                            "--new-on",
                            head,
                            "--repo",
                            self.scope.repo_id.as_str(),
                        ]
                        .map(str::to_owned)
                        .to_vec()
                    } else {
                        Vec::new()
                    },
                }
            }
            reason::HIDDEN_REVISION => Advice::hint(
                "That commit was rewritten since it was read (a snapshot, or another write); name the change, or its current commit from `reef log`.",
            ),
            reason::OPERATION_NOT_UNDOABLE => Advice::hint(or(
                daemon_hint,
                "Creating, releasing and moving workspaces, git ref imports, merges and the root cannot be undone; release or move the workspace instead.",
            )),
            reason::OPERATION_NOT_IN_HISTORY => Advice {
                hint: "That operation is not in the current history; `reef op log` lists the ones that are.".to_owned(),
                next: self.op_log(),
            },
            reason::TOO_FAR_BEHIND => Advice {
                hint: "The stream's position is too far back; read history with `reef op log`, then watch from now.".to_owned(),
                next: self.op_log(),
            },
            reason::OPERATION_LOG_REWRITTEN => Advice {
                hint: "Garbage collection rewrote the operation log since that point; look it up again with --at, or read history with `reef op log`.".to_owned(),
                next: self.op_log(),
            },
            reason::OPERATION_NOT_RETAINED => Advice::hint(format!(
                "The operation log starts at {}: older operations were garbage-collected, or the repository is newer; pick a time at or after it.",
                get("oldest_at")
            )),
            reason::TOO_FAR_BACK => Advice {
                hint: "More than 100,000 operations ended after that time; page back with `reef op log --at-op <OP>` from an older operation.".to_owned(),
                next: self.op_log(),
            },
            reason::OPERATION_SUPERSEDED => Advice {
                hint: "Later operations changed what it did; undo them first, newest first."
                    .to_owned(),
                next: self.op_log(),
            },
            reason::INVALID_CHANGE_ID => {
                Advice::hint("--change takes a change id prefix, in hex or reverse hex.")
            }
            reason::TOO_MANY_PRESENCE_ENTRIES => Advice::hint(
                "Replace your entry instead of reporting a new one: pass --id with the id a report printed, or the same --id-file each time; reef presence clear ends one.",
            ),
            reason::PATH_NOT_FOUND if !get("commit_id").is_empty() => {
                let commit = get("commit_id");
                let mut words = vec!["file", "list"];
                let parent = parent(get("path"));
                if !parent.is_empty() {
                    words.push(parent);
                }
                words.extend(["-r", commit]);
                Advice {
                    hint: format!("No such path at {}; list its directory.", short(commit)),
                    next: self.scoped(&words),
                }
            }
            reason::NOT_A_FILE | reason::NOT_A_DIRECTORY if is_submodule(meta) => {
                Advice::hint("It is a git submodule; Reef reads no files inside one.")
            }
            reason::NOT_A_FILE if !get("commit_id").is_empty() => Advice {
                hint: "It is a directory; list it instead.".to_owned(),
                next: self.scoped(&["file", "list", get("path"), "-r", get("commit_id")]),
            },
            reason::NOT_A_DIRECTORY if !get("commit_id").is_empty() => Advice {
                hint: "It is not a directory; read it instead.".to_owned(),
                next: self.scoped(&["file", "read", get("path"), "-r", get("commit_id")]),
            },
            // Evidence (R3.01).
            reason::INVALID_EVIDENCE | reason::SIGNATURE_INVALID => Advice::hint(or(
                daemon_hint,
                "docs/evidence.md gives the format: one ed25519 signature over the DSSE encoding of an in-toto Statement about one tree.",
            )),
            reason::TREE_NOT_FOUND => Advice {
                hint: format!(
                    "This repository holds no tree {}; evidence is about a tree of a revision here, as `reef show` prints it.",
                    short(get("tree_id"))
                ),
                next: self.scoped(&["show"]),
            },
            reason::EVIDENCE_TREE_MISMATCH if !get("commit_id").is_empty() => Advice {
                hint: format!(
                    "Commit {} has tree {}, not the envelope's {}; add it without -r, or sign a claim about that tree.",
                    short(get("commit_id")),
                    short(get("commit_tree_id")),
                    short(get("tree_id"))
                ),
                next: self.scoped(&["show", get("commit_id")]),
            },
            reason::CONFLICTED_REVISION => Advice {
                hint: "Resolve the conflict first; a conflicted change has no single tree to hold evidence.".to_owned(),
                next: self.scoped(&["status"]),
            },
            reason::INVALID_TREE_ID => Advice {
                hint: "--tree takes a full tree id in lowercase hex, as `reef show` prints it.".to_owned(),
                next: self.scoped(&["show"]),
            },
            reason::INVALID_EVIDENCE_ID | reason::EVIDENCE_NOT_FOUND => Advice {
                hint: "Name evidence by its id or a unique prefix of at least 4 hex digits; `reef evidence list` prints them.".to_owned(),
                next: self.scoped(&["evidence", "list"]),
            },
            reason::AMBIGUOUS_EVIDENCE_ID => Advice::hint(format!(
                "That prefix matches {}; give more of the id.",
                get("evidence_ids").replace(',', ", ")
            )),
            // Artifacts (R3.02).
            reason::INVALID_ARTIFACT_DIGEST | reason::ARTIFACT_NOT_FOUND
                if get("sha256").len() < 64 =>
            {
                Advice {
                    hint: "Name an artifact by its SHA-256, or a unique prefix of at least 4 hex digits of a stored one; `reef evidence show <id>` prints the digests evidence names.".to_owned(),
                    next: self.scoped(&["evidence", "list"]),
                }
            }
            reason::ARTIFACT_NOT_FOUND => Advice::hint(or(
                daemon_hint,
                "Nothing here stores or names that digest; upload the file with `reef evidence artifact upload <file>`.",
            )),
            reason::AMBIGUOUS_ARTIFACT_DIGEST => Advice::hint(format!(
                "That prefix matches {}; give more of the digest.",
                get("sha256s").replace(',', ", ")
            )),
            reason::ARTIFACT_COLLECTED => Advice::hint(format!(
                "Retention removed the bytes, or Reef dropped them as damaged or missing, at {}; run the check again, or upload the same file with `reef evidence artifact upload <file>`, which stores it again.",
                get("collected_at")
            )),
            reason::ARTIFACT_DAMAGED => Advice::hint(
                "The stored file was changed, truncated or removed behind the daemon; upload the genuine file with `reef evidence artifact upload <file>` to repair it.",
            ),
            reason::ARTIFACT_TOO_LARGE => Advice::hint(format!(
                "The daemon stores artifacts of at most {} bytes: compress or trim the file, or raise [artifacts] max_object_size in its config.toml.",
                get("max_object_size")
            )),
            reason::ARTIFACT_DIGEST_MISMATCH => Advice::hint(
                "The file changed after it was hashed; run the command again once whatever writes it has finished.",
            ),
            reason::INVALID_ARTIFACT_RANGE => Advice::hint(format!(
                "--offset is past the artifact's {} bytes; `reef evidence artifact show` prints its size.",
                get("size")
            )),
            reason::ARTIFACT_OFFSET_MISMATCH => Advice {
                hint: format!(
                    "Another upload of the same bytes moved on to byte {}; run the command again, which resumes from there.",
                    get("received")
                ),
                next: self.argv.clone(),
            },
            // Operator identities and session keys (R3.03).
            reason::IDENTITY_NOT_FOUND if get("name").is_empty() => Advice {
                hint: "This daemon has no default identity: name one with --identity, or set [session_keys] default_identity.".to_owned(),
                next: vec!["reef".into(), "identity".into(), "list".into()],
            },
            reason::IDENTITY_NOT_FOUND => Advice {
                hint: format!("No identity is named {}; `reef identity list` shows them.", get("name")),
                next: vec!["reef".into(), "identity".into(), "list".into()],
            },
            reason::IDENTITY_REVOKED => Advice::hint(format!(
                "Identity {} was revoked at {}: it gets no keys and links no tokens. Use another identity.",
                get("name"),
                get("revoked_at")
            )),
            reason::IDENTITY_EXISTS => Advice::hint(if get("revoked") == "true" {
                "A revoked identity has that name, and names are never reused: pick another."
            } else {
                "An identity has that name; pick another, or use it."
            }),
            reason::INVALID_IDENTITY_NAME => Advice::hint(
                "Identity names are lowercase letters, digits, '.', '_' and '-', starting with a letter or digit, at most 63.",
            ),
            reason::SESSION_KEY_REFUSED => Advice::hint(match get("rule") {
                "ci_over_socket" => "A ci identity's keys are issued only to a remote token linked to it (`reef remote token create <name> --scope write --identity <ci>`); on this machine, use a person identity.",
                "human_over_remote" => "--actor human is issued only on the daemon's machine; through a remote daemon, use --actor agent or executor.",
                "human_for_ci" => "A ci identity's keys are agent or executor: drop --actor human.",
                "token_not_linked" => "This remote's token is linked to no identity; ask the daemon's owner for one made with `reef remote token create <name> --scope write --identity <identity>`.",
                "token_identity_mismatch" => "Through a remote daemon, keys are issued only for the token's identity: drop --identity.",
                "session_revoked" => "That session is revoked: leave --session out to start a new one.",
                _ => "Renew a session with its first key's identity and actor, or leave --session out.",
            }),
            reason::TOO_MANY_SESSION_KEYS => Advice {
                hint: format!(
                    "Identity {} holds {} unexpired keys; revoke unused sessions, or wait for keys to expire.",
                    get("identity"),
                    get("limit")
                ),
                next: vec![
                    "reef".into(),
                    "identity".into(),
                    "session".into(),
                    "list".into(),
                    "--identity".into(),
                    get("identity").to_owned(),
                ],
            },
            reason::INVALID_SESSION_KEY_REQUEST if get("field") == "lifetime" => Advice::hint(
                "--lifetime is from 5m to the daemon's [session_keys] max_lifetime (`reef config show`).",
            ),
            reason::SESSION_KEY_NOT_FOUND | reason::AMBIGUOUS_SESSION_KEY_ID => Advice {
                hint: "Name a key by its id or a unique prefix of at least 4 hex digits, and a session by its full id.".to_owned(),
                next: vec![
                    "reef".into(),
                    "identity".into(),
                    "session".into(),
                    "list".into(),
                    "--all".into(),
                ],
            },
            reason::INVALID_REVOCATION => Advice::hint(
                "--since takes a time at or before now; give it or --since-issued (--since-created), not both.",
            ),
            reason::DEFAULT_IDENTITY_UNAVAILABLE => Advice {
                hint: format!(
                    "The daemon has no default identity ({}): pass --identity, or fix [session_keys] default_identity in its config.toml and restart it.",
                    get("problem")
                ),
                next: vec!["reef".into(), "identity".into(), "list".into()],
            },
            reason::IDENTITY_IS_DEFAULT => Advice::hint(format!(
                "{} is the default identity: set [session_keys] default_identity to another live person identity and restart the daemon, then revoke it.",
                get("name")
            )),
            reason::AUTHORITY_NOT_FOUND | reason::AMBIGUOUS_AUTHORITY_ID => Advice {
                hint: "Name an authority by its key id or a unique prefix of at least 4 hex digits.".to_owned(),
                next: vec!["reef".into(), "identity".into(), "authority".into(), "show".into()],
            },
            reason::AUTHORITY_IS_CURRENT => Advice::hint(
                "That is the current authority: `reef identity authority rotate --revoke` retires and revokes it.",
            ),
            reason::AUTHORITY_UNAVAILABLE => Advice::hint(format!(
                "The daemon cannot write its authority key at {}; make that directory writable by the daemon's user.",
                get("path")
            )),
            // Sigstore keyless keys (R3.42).
            reason::SIGSTORE_IDENTITY_UNMATCHED => Advice::hint(format!(
                "No identity accepts this keyless certificate. On the daemon's machine: reef identity oidc add <identity> --issuer {} --subject {}",
                get("issuer"),
                get("subject")
            )),
            reason::INVALID_SIGSTORE_BUNDLE => Advice::hint(format!(
                "The keyless bundle fails at {}: {}",
                get("step"),
                get("problem")
            )),
            reason::SIGSTORE_UNAVAILABLE => Advice::hint(if get("problem") == "disabled" {
                "Keyless keys are off on this daemon ([sigstore] enabled = false); sign without --keyless, or turn them on."
            } else {
                "The daemon's Sigstore trusted root did not load: fix [sigstore] trusted_root in its config.toml and restart it."
            }),
            reason::INVALID_OIDC_MATCH => Advice::hint(
                "Give the issuer as an https:// URL and the subject exactly as the certificate's SAN (an email or a URI), both visible ASCII.",
            ),
            reason::OIDC_MATCH_EXISTS => Advice {
                hint: format!(
                    "Identity {} already accepts that issuer and subject; revoke its match first (its id is in `reef identity show {}`).",
                    get("identity"),
                    get("identity")
                ),
                next: vec![
                    "reef".into(),
                    "identity".into(),
                    "show".into(),
                    get("identity").to_owned(),
                ],
            },
            reason::OIDC_MATCH_NOT_FOUND => Advice::hint(
                "`reef identity show <identity>` lists an identity's OIDC matches with their ids.",
            ),
            reason::SNAPSHOT_FAILED if self.snapshots_first => Advice {
                hint: "The workspace could not be snapshotted; --no-snapshot reads its last snapshot."
                    .to_owned(),
                next: with_no_snapshot(&self.argv),
            },
            _ => return None,
        };
        Some(advice)
    }

    /// `reef <words>` and the scope's flags.
    fn scoped(&self, words: &[&str]) -> Vec<String> {
        let mut argv = vec!["reef".to_owned()];
        argv.extend(words.iter().map(|word| (*word).to_owned()));
        argv.extend(self.scope.flags());
        argv
    }

    /// `reef op log --repo <id>`.
    fn op_log(&self) -> Vec<String> {
        ["reef", "op", "log", "--repo", &self.scope.repo_id]
            .map(str::to_owned)
            .to_vec()
    }
}

/// A revset naming the commits an ambiguous `revision` names: the commit
/// ids the error lists (up to ten), which `log` takes whatever the revision
/// was (a divergent change id, which jj refuses as a bare symbol, a
/// conflicted bookmark, a revset of several); the revision itself when the
/// error lists none.
fn every_commit(revision: &str, commit_ids: &str) -> String {
    if commit_ids.is_empty() {
        revision.to_owned()
    } else {
        commit_ids.replace(',', "|")
    }
}

fn or(hint: String, default: &str) -> String {
    if hint.is_empty() {
        default.to_owned()
    } else {
        hint
    }
}

/// Whether an `IMMUTABLE_REVISION` `head` names a bookmark rather than a
/// tag. A tag's `head` is `tag <name>` (the daemon's `ImmutableHead`
/// display), and bookmarks have no whitespace; `tag v1` would be a broken
/// revset in `next`.
fn is_bookmark_head(head: &str) -> bool {
    !head.is_empty() && !head.chars().any(char::is_whitespace)
}

fn short(id: &str) -> String {
    id.chars().take(ID_WIDTH).collect()
}

/// The directory holding a repository-relative path; empty for the root.
fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn is_submodule(meta: &BTreeMap<String, String>) -> bool {
    meta.get("type").map(String::as_str) == Some("ENTRY_TYPE_SUBMODULE")
}

/// `argv` with `--no-snapshot` before a `--`, else at the end.
fn with_no_snapshot(argv: &[String]) -> Vec<String> {
    let mut next = argv.to_vec();
    let at = next
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(next.len());
    next.insert(at, "--no-snapshot".to_owned());
    next
}

/// The process's arguments with `reef` as the first word: the command as
/// it ran, which runs again from the same directory.
fn own_argv() -> Vec<String> {
    let mut argv: Vec<String> = std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    match argv.first_mut() {
        Some(first) => "reef".clone_into(first),
        None => argv.push("reef".to_owned()),
    }
    argv
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use reef_api::v1;
    use reef_error::{Classify as _, ErrorKind};

    use super::*;

    const REPO: &str = "aaaa000000000001";
    const WS: &str = "bbbb000000000001";
    const COMMIT: &str = "c0ffee0000000000000000000000000000000000";

    fn ctx() -> AdviceCtx {
        AdviceCtx {
            scope: Scope {
                repo_id: REPO.into(),
                workspace: Some(v1::Workspace {
                    id: WS.into(),
                    repo_id: REPO.into(),
                    ..v1::Workspace::default()
                }),
                dir: PathBuf::from("/ws"),
                from_flags: false,
            },
            revision: Some("abc".into()),
            operation_given: false,
            snapshots_first: true,
            argv: ["reef", "status", "--max-files", "5"]
                .map(str::to_owned)
                .to_vec(),
        }
    }

    /// A daemon error with `reason`, `metadata` and the daemon's `advice`,
    /// as a client receives it.
    fn daemon_error(
        kind: ErrorKind,
        reason_name: &str,
        metadata: &[(&str, &str)],
        advice: Option<Advice>,
    ) -> CliError {
        let advice = advice.unwrap_or_default();
        let detail = v1::ErrorDetail {
            kind: reef_client::error::proto_kind(kind).into(),
            reason: reason_name.to_owned(),
            chain: vec!["refused".to_owned()],
            hint: advice.hint,
            next: advice.next,
            metadata: metadata
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        };
        let status = reef_api::error::status(
            reef_client::error::code_of(kind),
            "refused".to_owned(),
            &detail,
        );
        CliError::Daemon(ClientError::from(status))
    }

    fn refined(ctx: &AdviceCtx, reason_name: &str, metadata: &[(&str, &str)]) -> Advice {
        let error = ctx.refine(daemon_error(
            ErrorKind::InvalidArgument,
            reason_name,
            metadata,
            Some(Advice::hint("the daemon's words")),
        ));
        assert_eq!(error.reason(), reason_name);
        error.advice().unwrap()
    }

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    /// A row: the reason, its metadata, and the `next` it gets.
    type Row = (&'static str, Vec<(&'static str, &'static str)>, Vec<String>);

    /// R2.27 test 21: each row's hint and `next`, every `next` a real
    /// `reef` argv with no placeholder.
    #[test]
    #[expect(clippy::too_many_lines, reason = "one row per reason")]
    fn advice_table() {
        let ctx = ctx();
        let rows: Vec<Row> = vec![
            (reason::WORKSPACE_REQUIRED, vec![], vec![]),
            (reason::INVALID_REVSET, vec![], vec![]),
            (reason::AMBIGUOUS_ID_PREFIX, vec![("prefix", "ab")], vec![]),
            (
                reason::AMBIGUOUS_REVISION,
                vec![("revision", "zyx"), ("commit_ids", "a,b")],
                argv(&["reef", "log", "-r", "a|b", "--workspace", WS]),
            ),
            (
                reason::REVISION_NOT_FOUND,
                vec![("revision", "nope")],
                argv(&["reef", "log", "--workspace", WS]),
            ),
            (reason::REVISION_REQUIRED, vec![], vec![]),
            (reason::WORKING_COPY_NOT_FOUND, vec![], vec![]),
            (
                reason::INVALID_OPERATION_ID,
                vec![],
                argv(&["reef", "op", "log", "--repo", REPO]),
            ),
            (
                reason::AMBIGUOUS_OPERATION_ID,
                vec![],
                argv(&["reef", "op", "log", "--repo", REPO]),
            ),
            (reason::INVALID_PATH, vec![("path", "/x")], vec![]),
            (
                reason::INVALID_COMMIT_ID,
                vec![],
                argv(&["reef", "show", "abc", "--workspace", WS]),
            ),
            (reason::INVALID_DESCRIPTION, vec![], vec![]),
            (
                reason::EXPECTED_COMMIT_MISMATCH,
                vec![("commit_id", COMMIT), ("expected_commit_id", "f")],
                argv(&["reef", "show", COMMIT, "--workspace", WS]),
            ),
            (reason::IMMUTABLE_REVISION, vec![], vec![]),
            (reason::HIDDEN_REVISION, vec![], vec![]),
            (reason::OPERATION_NOT_UNDOABLE, vec![], vec![]),
            (
                reason::OPERATION_NOT_IN_HISTORY,
                vec![],
                argv(&["reef", "op", "log", "--repo", REPO]),
            ),
            (
                reason::OPERATION_SUPERSEDED,
                vec![],
                argv(&["reef", "op", "log", "--repo", REPO]),
            ),
            (reason::INVALID_CHANGE_ID, vec![], vec![]),
            (
                reason::PATH_NOT_FOUND,
                vec![("path", "src/nope.rs"), ("commit_id", COMMIT)],
                argv(&[
                    "reef",
                    "file",
                    "list",
                    "src",
                    "-r",
                    COMMIT,
                    "--workspace",
                    WS,
                ]),
            ),
            (
                reason::NOT_A_FILE,
                vec![
                    ("path", "src"),
                    ("type", "ENTRY_TYPE_DIRECTORY"),
                    ("commit_id", COMMIT),
                ],
                argv(&[
                    "reef",
                    "file",
                    "list",
                    "src",
                    "-r",
                    COMMIT,
                    "--workspace",
                    WS,
                ]),
            ),
            (
                reason::NOT_A_DIRECTORY,
                vec![
                    ("path", "a.rs"),
                    ("type", "ENTRY_TYPE_FILE"),
                    ("commit_id", COMMIT),
                ],
                argv(&[
                    "reef",
                    "file",
                    "read",
                    "a.rs",
                    "-r",
                    COMMIT,
                    "--workspace",
                    WS,
                ]),
            ),
            (
                reason::SNAPSHOT_FAILED,
                vec![("workspace_id", WS)],
                argv(&["reef", "status", "--max-files", "5", "--no-snapshot"]),
            ),
        ];
        for (reason_name, metadata, next) in rows {
            let advice = refined(&ctx, reason_name, &metadata);
            assert!(!advice.hint.is_empty(), "{reason_name}");
            assert_eq!(advice.next, next, "{reason_name}");
            for word in &advice.next {
                assert!(!word.contains(['<', '>']), "{reason_name}: {word}");
            }
        }
        // A path at the root lists the root.
        let advice = refined(
            &ctx,
            reason::PATH_NOT_FOUND,
            &[("path", "nope.rs"), ("commit_id", COMMIT)],
        );
        assert_eq!(
            advice.next,
            argv(&["reef", "file", "list", "-r", COMMIT, "--workspace", WS])
        );
        assert!(advice.hint.contains("c0ffee000000;"), "{}", advice.hint);
        // A submodule has no next.
        let advice = refined(
            &ctx,
            reason::NOT_A_FILE,
            &[
                ("path", "vendor"),
                ("type", "ENTRY_TYPE_SUBMODULE"),
                ("commit_id", COMMIT),
            ],
        );
        assert!(advice.next.is_empty() && advice.hint.contains("submodule"));
        // The daemon's hint stays where the row keeps it.
        let advice = refined(&ctx, reason::REVISION_NOT_FOUND, &[("revision", "x")]);
        assert_eq!(advice.hint, "the daemon's words");
    }

    #[test]
    fn the_daemons_next_wins_and_unknown_reasons_keep_its_advice() {
        let ctx = ctx();
        let theirs = Advice::run("Pick one.", argv(&["reef", "ws", "list", "--all"]));
        let error = ctx.refine(daemon_error(
            ErrorKind::NotFound,
            reason::WORKSPACE_NOT_FOUND,
            &[],
            Some(theirs.clone()),
        ));
        assert!(matches!(error, CliError::Daemon(_)));
        assert_eq!(error.advice(), Some(theirs.clone()));
        // A write's snapshot failure keeps `reef ws inspect`.
        let inspect = Advice::run("Inspect it.", argv(&["reef", "ws", "inspect", WS]));
        let error = ctx.refine(daemon_error(
            ErrorKind::Conflict,
            reason::SNAPSHOT_FAILED,
            &[("workspace_id", WS)],
            Some(inspect.clone()),
        ));
        assert_eq!(error.advice(), Some(inspect));
        assert_eq!(error.kind(), ErrorKind::Conflict);
        let error = ctx.refine(daemon_error(
            ErrorKind::InvalidArgument,
            reason::TEXT_NOT_FOUND,
            &[],
            Some(Advice::hint("the daemon's words")),
        ));
        assert_eq!(error.advice().unwrap().hint, "the daemon's words");
    }

    /// #479: a refusal of what landed on a destination keeps the daemon's
    /// hint and its `next`, a command the CLI parses; trunk's refusal has
    /// no command and keeps the table's hint.
    #[test]
    fn a_landed_refusal_keeps_the_daemons_next() {
        use clap::Parser as _;
        let ctx = ctx();
        let landed = Advice::run(
            "That commit has landed on release, and landed history is not rewritten. Make a new change on top of release instead.",
            argv(&["reef", "ws", "create", "--new-on", "release"]),
        );
        let error = ctx.refine(daemon_error(
            ErrorKind::Conflict,
            reason::IMMUTABLE_REVISION,
            &[("commit_id", COMMIT), ("head", "release")],
            Some(landed.clone()),
        ));
        let advice = error.advice().unwrap();
        assert_eq!(advice.hint, landed.hint);
        assert_eq!(
            advice.next,
            argv(&[
                "reef", "ws", "create", "--new-on", "release", "--repo", REPO,
            ])
        );
        assert_eq!(error.metadata().get("head").unwrap(), "release");
        crate::cli::Cli::try_parse_from(&advice.next).unwrap();
        let trunk = ctx.refine(daemon_error(
            ErrorKind::Conflict,
            reason::IMMUTABLE_REVISION,
            &[("commit_id", COMMIT)],
            None,
        ));
        let trunk = trunk.advice().unwrap();
        assert!(trunk.hint.starts_with("Trunk and tags"), "{trunk:?}");
        assert_eq!(trunk.next, Vec::<String>::new());
    }

    /// #564: a refusal on a landing destination other than trunk keeps the
    /// daemon's hint naming the destination, and its `next` carries `--repo`
    /// so it runs from outside the checkout (#561).
    #[test]
    fn a_destination_refusal_names_the_destination_and_carries_the_repo() {
        let ctx = ctx();
        let error = ctx.refine(daemon_error(
            ErrorKind::Conflict,
            reason::IMMUTABLE_REVISION,
            &[("commit_id", COMMIT), ("head", "release")],
            Some(Advice::hint(
                "That commit is already on release; it cannot move.",
            )),
        ));
        let advice = error.advice().unwrap();
        assert_eq!(
            advice.hint,
            "That commit is already on release; it cannot move."
        );
        assert_eq!(
            advice.next,
            argv(&[
                "reef", "ws", "create", "--new-on", "release", "--repo", REPO,
            ])
        );
    }

    /// #564 review: a refusal under a tag has `head` `tag <name>`, which is
    /// not a bookmark, so it gets no `next` rather than a broken revset.
    #[test]
    fn a_tag_refusal_gets_no_next() {
        let ctx = ctx();
        let error = ctx.refine(daemon_error(
            ErrorKind::Conflict,
            reason::IMMUTABLE_REVISION,
            &[("commit_id", COMMIT), ("head", "tag v1")],
            Some(Advice::hint(
                "That commit is already on tag v1; it cannot move.",
            )),
        ));
        let advice = error.advice().unwrap();
        assert_eq!(
            advice.hint,
            "That commit is already on tag v1; it cannot move."
        );
        assert_eq!(advice.next, Vec::<String>::new());
    }

    /// R2.27 test 18: a page error, or a missing operation the command was
    /// not given, runs the command again; one it was given lists them.
    #[test]
    fn page_errors_rerun() {
        let mut ctx = ctx();
        for reason_name in [reason::INVALID_PAGE_TOKEN, reason::OPERATION_NOT_FOUND] {
            let advice = refined(&ctx, reason_name, &[]);
            assert!(
                advice.hint.contains("run the command again"),
                "{reason_name}"
            );
            assert_eq!(advice.next, ctx.argv, "{reason_name}");
        }
        ctx.operation_given = true;
        let advice = refined(&ctx, reason::OPERATION_NOT_FOUND, &[("operation_id", "ab")]);
        assert_eq!(advice.next, argv(&["reef", "op", "log", "--repo", REPO]));
    }

    #[test]
    fn ambiguous_revisions_list_their_commits() {
        assert_eq!(every_commit("zypo", "c0ffee,d00d"), "c0ffee|d00d");
        assert_eq!(every_commit("cafe", ""), "cafe");
    }

    #[test]
    fn no_snapshot_goes_before_a_double_dash() {
        assert_eq!(
            with_no_snapshot(&argv(&["reef", "diff", "--", "-weird"])),
            argv(&["reef", "diff", "--no-snapshot", "--", "-weird"])
        );
    }

    #[test]
    fn metadata_survives_refinement() {
        let error = ctx().refine(daemon_error(
            ErrorKind::Conflict,
            reason::EXPECTED_COMMIT_MISMATCH,
            &[("commit_id", COMMIT), ("expected_commit_id", "f")],
            None,
        ));
        assert_eq!(error.metadata().get("commit_id").unwrap(), COMMIT);
        assert_eq!(error.exit_code(), 5);
    }
}
