//! The `instruction.pending` and `instruction.quote` messages (R3.46,
//! ADR 0120): ids, counts and names, never the instruction's text, its
//! anchor, its help text or the estimate's other parts. The runner gets the
//! text from its claim.

use reef_api::v1;
use serde::Serialize;

use super::MAX_PAYLOAD;
use crate::model::{RepositoryRecord, WorkspaceRecord};

/// The message type for a pending instruction.
const INSTRUCTION_PENDING: &str = "instruction.pending";
/// The message type asking a runner for a quote.
const INSTRUCTION_QUOTE: &str = "instruction.quote";

/// A message over [`MAX_PAYLOAD`].
#[derive(Debug, thiserror::Error)]
#[error("the message is over 16 KiB")]
pub(crate) struct TooLong;

#[derive(Serialize)]
struct Envelope<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    timestamp: String,
    data: Data<'a>,
}

#[derive(Serialize)]
struct Data<'a> {
    endpoint: &'a str,
    instruction: Instruction<'a>,
    repo: Repo,
    change: Change<'a>,
    target: Target<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    claim: Option<Vec<String>>,
}

#[derive(Serialize)]
struct Instruction<'a> {
    id: &'a str,
    text_sha256: &'a str,
    text_bytes: usize,
    reply_to: Option<&'a str>,
    author: Author<'a>,
}

#[derive(Serialize)]
struct Author<'a> {
    actor: Option<&'static str>,
    identity: Option<&'a str>,
}

#[derive(Serialize)]
struct Repo {
    id: String,
    root: String,
}

#[derive(Serialize)]
struct Change<'a> {
    id: &'a str,
    round: u32,
}

#[derive(Serialize)]
struct Target<'a> {
    source: Option<&'static str>,
    client_session: Option<&'a str>,
    harness: Option<&'a str>,
    model: Option<&'a str>,
    agent: Option<&'a str>,
    workspace: Option<Workspace<'a>>,
    last_seen_at: Option<String>,
}

#[derive(Serialize)]
struct Workspace<'a> {
    id: &'a str,
    path: Option<String>,
}

fn non_empty(text: &str) -> Option<&str> {
    (!text.is_empty()).then_some(text)
}

fn source_name(value: i32) -> Option<&'static str> {
    Some(match v1::TargetSource::try_from(value) {
        Ok(v1::TargetSource::Proposal) => "proposal",
        Ok(v1::TargetSource::Provenance) => "provenance",
        Ok(v1::TargetSource::None) => "none",
        Ok(v1::TargetSource::HelpRequest) => "help_request",
        Ok(v1::TargetSource::Unspecified) | Err(_) => return None,
    })
}

/// The message for `comment` (a pending instruction), for `endpoint`, with
/// its repository and its target workspace when still registered.
pub(crate) fn instruction_pending(
    endpoint: &str,
    comment: &v1::Comment,
    repo: &RepositoryRecord,
    workspace: Option<&WorkspaceRecord>,
) -> Result<Vec<u8>, TooLong> {
    message(
        INSTRUCTION_PENDING,
        endpoint,
        comment,
        repo,
        workspace,
        true,
    )
}

/// The message asking `endpoint` for a quote for `comment` (an instruction
/// awaiting confirmation): the pending message's payload without `claim`
/// and with the creation time.
pub(crate) fn instruction_quote(
    endpoint: &str,
    comment: &v1::Comment,
    repo: &RepositoryRecord,
    workspace: Option<&WorkspaceRecord>,
) -> Result<Vec<u8>, TooLong> {
    message(INSTRUCTION_QUOTE, endpoint, comment, repo, workspace, false)
}

fn message(
    kind: &str,
    endpoint: &str,
    comment: &v1::Comment,
    repo: &RepositoryRecord,
    workspace: Option<&WorkspaceRecord>,
    with_claim: bool,
) -> Result<Vec<u8>, TooLong> {
    let instruction = comment.instruction.as_ref();
    let target = instruction.and_then(|instruction| instruction.target.as_ref());
    let timestamp = instruction
        .and_then(|instruction| instruction.confirmed_at.as_ref())
        .or(comment.created_at.as_ref())
        .map_or_else(String::new, reef_client::json::rfc3339);
    let root = repo.root.display().to_string();
    let client_session = target
        .map(|target| target.client_session.as_str())
        .and_then(non_empty);
    let claim = with_claim.then(|| {
        let mut claim: Vec<String> = vec![
            "reef".to_owned(),
            "comment".to_owned(),
            "next".to_owned(),
            "--repo".to_owned(),
            root.clone(),
            "--id".to_owned(),
            comment.id.clone(),
            "--webhook".to_owned(),
        ];
        if let Some(session) = client_session {
            claim.push("--client-session".to_owned());
            claim.push(session.to_owned());
        } else {
            claim.push("--take".to_owned());
            claim.push("--change".to_owned());
            claim.push(comment.change_id.clone());
        }
        claim
    });
    let workspace_id = target
        .map(|target| target.workspace_id.as_str())
        .and_then(non_empty);
    let workspace = workspace_id.map(|id| Workspace {
        id,
        path: workspace
            .filter(|record| record.id.as_hex() == id)
            .map(|record| record.path.display().to_string()),
    });
    let model = instruction
        .and_then(|instruction| instruction.estimate.as_ref())
        .and_then(|estimate| non_empty(&estimate.model));
    let author = comment.author.as_ref();
    let payload = Envelope {
        kind,
        timestamp,
        data: Data {
            endpoint,
            instruction: Instruction {
                id: &comment.id,
                text_sha256: &comment.text_sha256,
                text_bytes: comment.text.len(),
                reply_to: non_empty(&comment.reply_to),
                author: Author {
                    actor: author
                        .and_then(|author| reef_client::json::transition_actor_name(author.actor)),
                    identity: author
                        .map(|author| author.identity.as_str())
                        .and_then(non_empty),
                },
            },
            repo: Repo {
                id: repo.id.as_hex(),
                root,
            },
            change: Change {
                id: &comment.change_id,
                round: comment.round,
            },
            target: Target {
                source: target.and_then(|target| source_name(target.source)),
                client_session,
                harness: target
                    .map(|target| target.harness.as_str())
                    .and_then(non_empty),
                model,
                agent: target
                    .map(|target| target.agent.as_str())
                    .and_then(non_empty),
                workspace,
                last_seen_at: target
                    .and_then(|target| target.last_seen_at.as_ref())
                    .map(reef_client::json::rfc3339),
            },
            claim,
        },
    };
    let body = serde_json::to_vec(&payload).map_err(|_| TooLong)?;
    if body.len() > MAX_PAYLOAD {
        return Err(TooLong);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::model::{RepoId, Timestamp, WorkspaceId};

    fn comment(client_session: &str) -> v1::Comment {
        v1::Comment {
            id: "cmt_8f3a0c2d91e4b675".into(),
            change_id: "7f0c0000000000000000000000000001".into(),
            round: 2,
            reply_to: String::new(),
            text: "TEXT-MARKER rename the widget".into(),
            text_sha256: "5e8f000000000000000000000000000000000000000000000000000000000001".into(),
            anchor: Some(v1::CommentAnchor {
                path: "ANCHOR-MARKER/src/lib.rs".into(),
                ..v1::CommentAnchor::default()
            }),
            author: Some(v1::CommentAuthor {
                actor: v1::TransitionActor::Human.into(),
                identity: "alice".into(),
                ..v1::CommentAuthor::default()
            }),
            created_at: Some(prost_types::Timestamp {
                seconds: 1_766_000_000,
                nanos: 0,
            }),
            instruction: Some(v1::Instruction {
                summary: "SUMMARY-MARKER".into(),
                confirmed_at: Some(prost_types::Timestamp {
                    seconds: 1_766_000_000,
                    nanos: 250_000_000,
                }),
                target: Some(v1::InstructionTarget {
                    source: v1::TargetSource::Proposal.into(),
                    client_session: client_session.into(),
                    harness: "claude-code".into(),
                    agent: "claude-code".into(),
                    workspace_id: "bbbb000000000001".into(),
                    last_seen_at: Some(prost_types::Timestamp {
                        seconds: 1_766_000_000,
                        nanos: 0,
                    }),
                    ..v1::InstructionTarget::default()
                }),
                estimate: Some(v1::InstructionEstimate {
                    model: "sonnet".into(),
                    ..v1::InstructionEstimate::default()
                }),
                ..v1::Instruction::default()
            }),
            ..v1::Comment::default()
        }
    }

    fn repo() -> RepositoryRecord {
        RepositoryRecord {
            id: "a3dda866c7e8f343".parse::<RepoId>().unwrap(),
            root: PathBuf::from("/Users/alice/src/app"),
            jj_repo_path: PathBuf::from("/Users/alice/src/app/.jj/repo"),
            colocated: false,
            registered_at: Timestamp(1),
            tracked_files: None,
        }
    }

    fn workspace() -> WorkspaceRecord {
        WorkspaceRecord {
            id: "bbbb000000000001".parse::<WorkspaceId>().unwrap(),
            repo_id: repo().id,
            owner: "owner".into(),
            purpose: String::new(),
            change_id: String::new(),
            commit_id: String::new(),
            base_tree_id: String::new(),
            backend: String::new(),
            path: PathBuf::from("/Users/alice/.reef/ws/one"),
            state_dir: PathBuf::from("/Users/alice/.reef/state/one"),
            lease_id: None,
            state: crate::model::WorkspaceState::Active,
            divergent: false,
            attention: None,
            created_at: Timestamp(1),
            last_snapshot_at: None,
            last_snapshot_op: None,
            watcher: crate::model::WatcherKind::Notify,
            remote_token_id: None,
        }
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one payload's every key and both claim forms, checked together"
    )]
    fn the_payload_names_no_text() {
        let body = instruction_pending(
            "runner",
            &comment("4f1c2b7e-session"),
            &repo(),
            Some(&workspace()),
        )
        .unwrap();
        let text = String::from_utf8(body.clone()).unwrap();
        for marker in [
            "TEXT-MARKER",
            "ANCHOR-MARKER",
            "SUMMARY-MARKER",
            "rename the widget",
        ] {
            assert!(!text.contains(marker), "{marker} in {text}");
        }
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let mut top: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        top.sort_unstable();
        assert_eq!(top, ["data", "timestamp", "type"]);
        assert_eq!(value["type"], "instruction.pending");
        assert_eq!(value["timestamp"], "2025-12-17T19:33:20.250Z");
        let data = value["data"].as_object().unwrap();
        let mut keys: Vec<&str> = data.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "change",
                "claim",
                "endpoint",
                "instruction",
                "repo",
                "target"
            ]
        );
        let mut keys: Vec<&str> = data["instruction"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["author", "id", "reply_to", "text_bytes", "text_sha256"]
        );
        assert_eq!(data["instruction"]["id"], "cmt_8f3a0c2d91e4b675");
        assert_eq!(data["instruction"]["text_bytes"], 29);
        assert!(data["instruction"]["reply_to"].is_null());
        assert_eq!(data["instruction"]["author"]["actor"], "human");
        assert_eq!(data["instruction"]["author"]["identity"], "alice");
        assert_eq!(data["endpoint"], "runner");
        assert_eq!(data["repo"]["id"], "a3dda866c7e8f343");
        assert_eq!(data["repo"]["root"], "/Users/alice/src/app");
        assert_eq!(data["change"]["round"], 2);
        assert_eq!(data["target"]["source"], "proposal");
        assert_eq!(data["target"]["harness"], "claude-code");
        assert_eq!(data["target"]["model"], "sonnet");
        assert_eq!(data["target"]["workspace"]["id"], "bbbb000000000001");
        assert_eq!(
            data["target"]["workspace"]["path"],
            "/Users/alice/.reef/ws/one"
        );
        assert_eq!(data["target"]["last_seen_at"], "2025-12-17T19:33:20.000Z");
        assert_eq!(
            data["claim"],
            serde_json::json!([
                "reef",
                "comment",
                "next",
                "--repo",
                "/Users/alice/src/app",
                "--id",
                "cmt_8f3a0c2d91e4b675",
                "--webhook",
                "--client-session",
                "4f1c2b7e-session"
            ])
        );

        // Without a target client session the runner takes the instruction
        // on the change instead.
        let body = instruction_pending("runner", &comment(""), &repo(), None).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(value["data"]["target"]["client_session"].is_null());
        assert_eq!(
            value["data"]["claim"],
            serde_json::json!([
                "reef",
                "comment",
                "next",
                "--repo",
                "/Users/alice/src/app",
                "--id",
                "cmt_8f3a0c2d91e4b675",
                "--webhook",
                "--take",
                "--change",
                "7f0c0000000000000000000000000001"
            ])
        );
        assert_eq!(
            value["data"]["target"]["workspace"]["path"],
            serde_json::Value::Null,
            "the workspace is no longer registered"
        );
    }
}
