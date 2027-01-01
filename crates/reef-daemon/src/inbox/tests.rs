use reef_api::v1;

use super::*;

fn repo() -> RepoId {
    "aaaa000000000001".parse().unwrap()
}

fn at(ms: i64) -> prost_types::Timestamp {
    timestamp(Timestamp(ms))
}

fn status(state: v1::AutomaticState, missing: &[&str]) -> v1::AutomaticStatus {
    let mut status = v1::AutomaticStatus {
        missing: missing
            .iter()
            .map(|kind| v1::PolicyEvidenceNeed {
                kind: (*kind).to_owned(),
                attestors: vec!["release".to_owned()],
                ..v1::PolicyEvidenceNeed::default()
            })
            .collect(),
        missing_total: u32::try_from(missing.len()).unwrap(),
        ..v1::AutomaticStatus::default()
    };
    status.set_state(state);
    status
}

fn proposal(
    change: &str,
    automatic: Option<v1::AutomaticStatus>,
    recorded: i64,
) -> v1::ProposalEntry {
    let mut last = v1::ChangeTransition {
        recorded_at: Some(at(recorded)),
        ..v1::ChangeTransition::default()
    };
    last.set_to(v1::LifecycleState::Proposed);
    last.set_cause(v1::TransitionCause::Request);
    let mut lifecycle = v1::ChangeLifecycle {
        last: Some(last),
        commit_id: format!("commit-{change}"),
        ..v1::ChangeLifecycle::default()
    };
    lifecycle.set_state(v1::LifecycleState::Proposed);
    v1::ProposalEntry {
        change_id: change.to_owned(),
        lifecycle: Some(lifecycle),
        automatic,
        ..v1::ProposalEntry::default()
    }
}

/// A `BUDGET` status with one `budget` need per cap in `targets` (R3.20).
fn budget(targets: &[&str]) -> v1::AutomaticStatus {
    let mut status = v1::AutomaticStatus {
        missing: targets
            .iter()
            .map(|target| v1::PolicyEvidenceNeed {
                kind: "budget".to_owned(),
                target: (*target).to_owned(),
                ..v1::PolicyEvidenceNeed::default()
            })
            .collect(),
        missing_total: u32::try_from(targets.len()).unwrap(),
        next: vec![
            "reef".to_owned(),
            "evidence".to_owned(),
            "add".to_owned(),
            "--kind".to_owned(),
            "budget".to_owned(),
        ],
        ..v1::AutomaticStatus::default()
    };
    status.set_state(v1::AutomaticState::Budget);
    status
}

fn returned(entry: &mut v1::ProposalEntry, amended: bool) {
    let lifecycle = entry.lifecycle.as_mut().unwrap();
    lifecycle.amended = amended;
    let last = lifecycle.last.as_mut().unwrap();
    last.set_cause(v1::TransitionCause::Landing);
    last.reason = "checks: test failed on the batch's tree".to_owned();
}

fn help(id: &str, created: i64) -> v1::Comment {
    let mut help = v1::HelpRequest::default();
    help.set_state(v1::HelpState::Open);
    help.set_reason(v1::HelpReason::Decision);
    let mut comment = v1::Comment {
        id: id.to_owned(),
        change_id: "c1".to_owned(),
        help: Some(help),
        created_at: Some(at(created)),
        author: Some(v1::CommentAuthor {
            agent: "claude@a".to_owned(),
            ..v1::CommentAuthor::default()
        }),
        ..v1::Comment::default()
    };
    comment.set_kind(v1::CommentKind::HelpRequest);
    comment
}

fn instruction(id: &str, state: v1::InstructionState, actor: v1::TransitionActor) -> v1::Comment {
    let mut instruction = v1::Instruction::default();
    instruction.set_state(state);
    let mut author = v1::CommentAuthor::default();
    author.set_actor(actor);
    let mut comment = v1::Comment {
        id: id.to_owned(),
        instruction: Some(instruction),
        author: Some(author),
        ..v1::Comment::default()
    };
    comment.set_kind(v1::CommentKind::Instruction);
    comment
}

fn assignment(id: &str, state: v1::ConflictAssignmentState) -> v1::ConflictAssignment {
    let mut assignment = v1::ConflictAssignment {
        id: id.to_owned(),
        ..v1::ConflictAssignment::default()
    };
    assignment.set_state(state);
    assignment
}

/// A pair of two workspaces, `first` owned by `owner`, `second` by nobody,
/// created a millisecond apart from `created` seconds.
fn pair(
    first: &str,
    second: &str,
    owner: &str,
    paths: &[&str],
    count: u32,
    created: i64,
) -> crate::map::Pair {
    let mut first_record = crate::map::test_workspace(first, Timestamp(created * 1_000));
    first_record.owner = owner.to_owned();
    let second_record = crate::map::test_workspace(second, Timestamp(created * 1_000 + 1));
    crate::map::Pair {
        first: crate::map::Side {
            record: first_record,
            change_id: "1".repeat(32),
        },
        second: crate::map::Side {
            record: second_record,
            change_id: "2".repeat(32),
        },
        paths: paths.iter().map(|path| (*path).to_owned()).collect(),
        path_count: count,
    }
}

fn reason_of(entry: &v1::ProposalEntry) -> Option<Reason> {
    rules::place(rules::PROPOSAL, entry)
}

#[test]
fn every_reason_is_in_exactly_one_table() {
    let tables = rules::tables();
    for reason in Reason::ALL {
        let count = tables
            .iter()
            .flatten()
            .filter(|named| **named == reason)
            .count();
        assert_eq!(count, 1, "{reason:?}");
    }
}

#[test]
fn needs_rows_come_before_watching_rows() {
    for table in rules::tables() {
        assert!(rules::needs_first(&table), "{table:?}");
    }
}

#[test]
fn only_sign_offs_missing_is_needs_you_now() {
    let entry = proposal(
        "c1",
        Some(status(v1::AutomaticState::Needs, &["signoff"])),
        1,
    );
    assert_eq!(reason_of(&entry), Some(Reason::Signoff));
    assert_eq!(
        words::proposal(Reason::Signoff, &entry),
        "Needs a sign-off from release"
    );
}

#[test]
fn a_failed_check_beside_a_sign_off_is_the_agents() {
    let entry = proposal(
        "c1",
        Some(status(v1::AutomaticState::Needs, &["signoff", "test"])),
        1,
    );
    assert_eq!(reason_of(&entry), Some(Reason::InReview));
    let cut = {
        let mut status = status(v1::AutomaticState::Needs, &["signoff"]);
        status.missing_total = 25;
        proposal("c1", Some(status), 1)
    };
    assert_eq!(reason_of(&cut), Some(Reason::InReview));
}

// 11. R3.20: a spent proposal cap is needs-you-now, with the raise as its
// next; an agent's or the repository's is watching and reopens by itself.
#[test]
fn a_spent_proposal_budget_is_needs_you_now() {
    let entry = proposal("c1", Some(budget(&["proposal"])), 1);
    assert_eq!(reason_of(&entry), Some(Reason::Budget));
    assert_eq!(
        words::proposal(Reason::Budget, &entry),
        "Its compute budget is spent (proposal)"
    );
    let item = proposal_item(repo(), Reason::Budget, entry.clone());
    assert_eq!(item.next, entry.automatic.as_ref().unwrap().next);

    let watching = proposal("c2", Some(budget(&["repository"])), 1);
    assert_eq!(reason_of(&watching), Some(Reason::InReview));
    let words = words::proposal(Reason::InReview, &watching);
    assert!(words.starts_with("Held: the repository's"), "{words}");
    let agent = proposal("c3", Some(budget(&["agent"])), 1);
    let words = words::proposal(Reason::InReview, &agent);
    assert!(words.starts_with("Held: its agent's"), "{words}");
}

#[test]
fn returned_until_it_changes() {
    let mut entry = proposal("c1", None, 1);
    returned(&mut entry, false);
    assert_eq!(reason_of(&entry), Some(Reason::Returned));
    assert_eq!(
        words::proposal(Reason::Returned, &entry),
        "Came back from landing: a check failed"
    );
    returned(&mut entry, true);
    assert_eq!(reason_of(&entry), Some(Reason::InReview));
    let held = proposal("c2", Some(status(v1::AutomaticState::Returned, &[])), 1);
    assert_eq!(reason_of(&held), Some(Reason::Returned));
}

#[test]
fn a_returned_landing_the_service_retries_is_watched() {
    let mut retried = status(v1::AutomaticState::Returned, &[]);
    retried.reason = "busy".to_owned();
    retried.retrying = true;
    let mut entry = proposal("c1", Some(retried.clone()), 1);
    returned(&mut entry, false);
    assert_eq!(reason_of(&entry), Some(Reason::InReview));
    retried.retrying = false;
    let mut given_up = proposal("c2", Some(retried), 1);
    returned(&mut given_up, false);
    assert_eq!(reason_of(&given_up), Some(Reason::Returned));
}

#[test]
fn a_busy_return_the_service_has_not_seen_yet_is_watched() {
    let busy = |state: Option<v1::AutomaticState>| {
        let mut entry = proposal("c1", state.map(|state| status(state, &[])), 1);
        returned(&mut entry, false);
        entry
            .lifecycle
            .as_mut()
            .unwrap()
            .last
            .as_mut()
            .unwrap()
            .reason = "busy: main moved under 3 batches in a row".to_owned();
        reason_of(&entry)
    };
    assert_eq!(
        busy(Some(v1::AutomaticState::Queued)),
        Some(Reason::InReview),
        "the service queued it and will again"
    );
    assert_eq!(
        busy(Some(v1::AutomaticState::Ready)),
        Some(Reason::Returned),
        "a landing asked for by hand, on a destination that lands on request"
    );
    assert_eq!(busy(None), Some(Reason::Returned));
}

#[test]
fn a_rule_beside_a_sign_off_is_the_agents() {
    let entry = proposal(
        "c1",
        Some(status(v1::AutomaticState::Needs, &["signoff", "rule"])),
        1,
    );
    assert_eq!(reason_of(&entry), Some(Reason::InReview));
}

#[test]
fn no_executor_is_needs_you_now_and_off_is_watched() {
    let entry = proposal("c1", Some(status(v1::AutomaticState::NoExecutor, &[])), 1);
    assert_eq!(reason_of(&entry), Some(Reason::NoExecutor));
    let off = proposal("c2", Some(status(v1::AutomaticState::Off, &[])), 1);
    assert_eq!(reason_of(&off), Some(Reason::InReview));
    assert_eq!(
        words::proposal(Reason::InReview, &off),
        "In review; no policy judges it here"
    );
}

#[test]
fn instructions_by_person_and_agent() {
    use v1::InstructionState as S;
    use v1::TransitionActor as A;
    let place = |comment: &v1::Comment| rules::place(rules::INSTRUCTION, comment);
    assert_eq!(
        place(&instruction("i1", S::AwaitingConfirmation, A::Human)),
        Some(Reason::Confirm)
    );
    assert_eq!(
        place(&instruction("i2", S::AwaitingConfirmation, A::Agent)),
        None
    );
    assert_eq!(
        place(&instruction("i3", S::Running, A::Agent)),
        Some(Reason::InFlight)
    );
    assert_eq!(place(&instruction("i4", S::Done, A::Human)), None);
}

#[test]
fn classify_places_keys_and_orders_newest_first() {
    let mut workspace = v1::Workspace {
        id: "ws1".to_owned(),
        owner: "claude@b".to_owned(),
        last_snapshot_at: Some(at(5)),
        ..v1::Workspace::default()
    };
    workspace.set_attention(v1::Attention::WatchFailed);
    workspace.set_state(v1::WorkspaceState::Active);
    let buckets = classify(Sources {
        repo: repo(),
        proposals: vec![
            proposal(
                "c1",
                Some(status(v1::AutomaticState::Needs, &["signoff"])),
                3,
            ),
            proposal("c2", Some(status(v1::AutomaticState::Waiting, &[])), 4),
        ],
        help: vec![help("cmt1", 6)],
        instructions: vec![],
        assignments: vec![
            assignment("asg1", v1::ConflictAssignmentState::Unowned),
            assignment("asg2", v1::ConflictAssignmentState::Blocked),
        ],
        workspaces: vec![workspace],
        overlaps: vec![],
        now: Timestamp(10),
    });
    let keys: Vec<&str> = buckets
        .needs_you_now
        .iter()
        .map(|item| item.key.as_str())
        .collect();
    assert_eq!(
        keys,
        [
            "help:aaaa000000000001:cmt1",
            "workspace:aaaa000000000001:ws1",
            "proposal:aaaa000000000001:c1",
            "conflict:aaaa000000000001:asg1",
            "conflict:aaaa000000000001:asg2",
        ]
    );
    assert_eq!(buckets.needs_you_now_total, 5);
    assert_eq!(buckets.watching.len(), 1);
    assert_eq!(buckets.watching[0].key, "proposal:aaaa000000000001:c2");
    assert_eq!(buckets.watching[0].headline, "Waiting for its checks");
    assert_eq!(
        buckets.needs_you_now[0].headline,
        "claude@a asks for help with a decision"
    );
    assert_eq!(
        buckets.needs_you_now[1].headline,
        "Workspace claude@b: its file watch could not be attached"
    );
    assert_eq!(
        buckets.needs_you_now[3].next,
        ["reef", "conflict", "assign", "asg1", "--queue"]
    );
    assert_eq!(
        buckets.needs_you_now[4].next,
        ["reef", "conflict", "allow", "asg2"]
    );
}

#[test]
fn a_store_missing_workspace_says_not_mounted() {
    let mut workspace = v1::Workspace {
        id: "ws1".to_owned(),
        owner: "claude@b".to_owned(),
        ..v1::Workspace::default()
    };
    workspace.set_attention(v1::Attention::StoreMissing);
    assert_eq!(
        words::workspace(&workspace),
        "Workspace claude@b: a store it declares is not mounted"
    );
}

#[test]
fn a_bucket_is_cut_with_its_total() {
    let help: Vec<v1::Comment> = (0..250).map(|n| help(&format!("cmt{n}"), n)).collect();
    let buckets = classify(Sources {
        repo: repo(),
        help,
        ..Sources::empty(repo(), Timestamp(0))
    });
    assert_eq!(buckets.needs_you_now.len(), BUCKET_CAP);
    assert_eq!(buckets.needs_you_now_total, 250);
    assert_eq!(buckets.needs_you_now[0].key, "help:aaaa000000000001:cmt249");
    assert_eq!(buckets.keys.len(), 250, "the raise ledger keeps every key");
    assert!(
        buckets.keys.contains("help:aaaa000000000001:cmt0"),
        "past the cap"
    );
}

// 8
#[test]
fn a_pair_is_a_watching_item() {
    let pair = pair(
        "aaaaaaaaaaaaaaaa",
        "bbbbbbbbbbbbbbbb",
        "agent-a@host",
        &["src/lib.rs", "src/x.rs"],
        2,
        1_000,
    );
    let buckets = classify(Sources {
        overlaps: vec![pair],
        ..Sources::empty(repo(), Timestamp(0))
    });
    assert_eq!(buckets.needs_you_now.len(), 0);
    assert_eq!(buckets.needs_you_now_total, 0);
    assert_eq!(buckets.watching.len(), 1);
    let item = &buckets.watching[0];
    assert_eq!(
        item.key,
        "overlap:aaaa000000000001:aaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb"
    );
    assert_eq!(item.reason, Reason::Overlap);
    assert_eq!(item.reason.bucket(), Bucket::Watching);
    assert_eq!(
        item.headline,
        "aaaaaaaa (agent-a@host) and bbbbbbbb both change src/lib.rs (+1 more)"
    );
    assert_eq!(item.change_id, "");
    assert_eq!(item.commit_id, "");
    assert_eq!(
        item.next,
        ["reef", "ws", "map", "--repo", "aaaa000000000001"]
    );
    assert_eq!(item.since, Timestamp(1_000_001), "the newer workspace");
    let v1::inbox_item::Record::Overlap(message) = &item.record else {
        panic!("{item:?}");
    };
    assert_eq!(message.paths, ["src/lib.rs", "src/x.rs"]);
    assert_eq!(message.path_count, 2);
    let first = message.first.as_ref().unwrap();
    assert_eq!(first.workspace_id, "aaaaaaaaaaaaaaaa");
    assert_eq!(first.owner, "agent-a@host");
    let second = message.second.as_ref().unwrap();
    assert_eq!(second.workspace_id, "bbbbbbbbbbbbbbbb");
    assert_eq!(second.owner, "");
    let sent = item.clone().message(repo());
    assert_eq!(sent.raised, 0, "a Watching item is never raised");
    assert_eq!(sent.bucket(), v1::InboxBucket::Watching);
}

// Review #523 M1: a pair that is open now sorts as now, so it never falls
// past its bucket's 200-item cut, however old its workspaces are.
#[test]
fn an_open_pair_survives_the_watching_cut() {
    let pair = pair(
        "aaaaaaaaaaaaaaaa",
        "bbbbbbbbbbbbbbbb",
        "agent-a@host",
        &["src/lib.rs"],
        1,
        0,
    );
    let proposals: Vec<v1::ProposalEntry> = (0..250)
        .map(|n| {
            proposal(
                &format!("c{n}"),
                Some(status(v1::AutomaticState::Waiting, &[])),
                1_000 + n,
            )
        })
        .collect();
    let sources = |now: Timestamp| Sources {
        proposals: proposals.clone(),
        overlaps: vec![pair.clone()],
        ..Sources::empty(repo(), now)
    };
    let key = "overlap:aaaa000000000001:aaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb";

    let buckets = classify(sources(Timestamp(10_000)));
    assert_eq!(buckets.watching.len(), BUCKET_CAP);
    assert_eq!(buckets.watching_total, 251);
    assert_eq!(
        buckets.watching[0].key, key,
        "the open pair sorts ahead of older items"
    );
    assert_eq!(
        buckets.watching[0].since,
        Timestamp(1),
        "the wire keeps Pair::since, however it sorts"
    );

    // The same order on the next read, whatever `now` is.
    let later = classify(sources(Timestamp(20_000)));
    let first: Vec<&str> = buckets
        .watching
        .iter()
        .map(|item| item.key.as_str())
        .collect();
    let next: Vec<&str> = later
        .watching
        .iter()
        .map(|item| item.key.as_str())
        .collect();
    assert_eq!(next, first);
}

#[test]
fn refresh_kinds_are_the_triggers_union() {
    let operations = refresh_operations();
    assert!(operations.contains(&i32::from(OperationKind::Comment)));
    assert!(operations.contains(&i32::from(OperationKind::Snapshot)));
    assert!(operations.contains(&i32::from(OperationKind::Edit)));
    assert_eq!(
        refresh_presence(),
        [
            i32::from(PresenceKind::Automatic),
            i32::from(PresenceKind::Attention)
        ]
    );
    // 9: a snapshot or a file edit settles; the rest reads at once.
    assert!(settles(OperationKind::Snapshot));
    assert!(settles(OperationKind::Edit));
    assert!(!settles(OperationKind::Comment));
    assert!(!settles(OperationKind::Land));
}

#[test]
fn every_landing_reason_has_words() {
    let all = [
        "policy",
        "conflicted",
        "unlanded_parents",
        "amended",
        "destination",
        "busy",
        "failed",
        "checks",
        "unavailable",
        "empty",
        "alone",
        "dependency",
        "not_exportable",
    ];
    for text in all {
        let reason = crate::landing::Reason::parse(text).unwrap_or_else(|| panic!("{text}"));
        assert_eq!(reason.as_str(), text);
        assert!(!words::landing_words(reason).contains('_'), "{text}");
    }
}

#[test]
fn a_landed_subject_is_cut() {
    let base = DigestBase {
        seq: 0,
        from_mark: false,
    };
    for len in [127 << 10, 129 << 10, 2 << 20] {
        let landed = Landed {
            newest: vec![crate::db::inbox::LandedRow {
                change_id: "c".to_owned(),
                seq: 1,
                landed_at: Timestamp(1),
                agent: None,
            }],
            ..Landed::default()
        };
        let text = format!("x{}\n\nbody", "ö".repeat(len / 2));
        let subjects = HashMap::from([("c".to_owned(), text)]);
        let digest = digest(base, Timestamp(1), landed, &subjects);
        assert_eq!(digest.newest[0].subject, format!("x{}", "ö".repeat(99)));
    }
}

/// An escalated assignment (R3.29) waiting on `question`.
fn escalated(question: &str) -> v1::ConflictAssignment {
    let mut assignment = assignment("asg_1", v1::ConflictAssignmentState::Blocked);
    assignment.set_reason(v1::ConflictAssignmentReason::Intent);
    assignment.escalation = Some(v1::ConflictEscalation {
        help_request_id: question.to_owned(),
        escalations: 1,
        ..v1::ConflictEscalation::default()
    });
    assignment
}

/// An open help request with reason `intent`.
fn intent_question(id: &str) -> v1::Comment {
    let mut comment = help(id, 1_000);
    if let Some(help) = comment.help.as_mut() {
        help.set_reason(v1::HelpReason::Intent);
        help.assignment_id = "asg_1".to_owned();
    }
    comment
}

fn sources(help: Vec<v1::Comment>, assignments: Vec<v1::ConflictAssignment>) -> Sources {
    Sources {
        repo: repo(),
        proposals: Vec::new(),
        help,
        instructions: Vec::new(),
        assignments,
        workspaces: Vec::new(),
        overlaps: Vec::new(),
        now: Timestamp(2_000),
    }
}

/// R3.29 test 20: an escalation is one item, the question with its answer
/// box; withdrawn, the assignment takes its place, and both say what to
/// build.
#[test]
fn one_item_per_escalation() {
    let buckets = classify(sources(
        vec![intent_question("cmt_1")],
        vec![escalated("cmt_1")],
    ));
    let items = &buckets.needs_you_now;
    assert_eq!(items.len(), 1, "{items:#?}");
    assert_eq!(items[0].key, "help:aaaa000000000001:cmt_1");
    assert_eq!(items[0].reason, Reason::Help);
    assert!(
        items[0].headline.contains("what to build"),
        "{}",
        items[0].headline
    );

    // With the question withdrawn, the assignment is the item.
    let buckets = classify(sources(Vec::new(), vec![escalated("cmt_1")]));
    let items = &buckets.needs_you_now;
    assert_eq!(items.len(), 1, "{items:#?}");
    assert_eq!(items[0].key, "conflict:aaaa000000000001:asg_1");
    assert_eq!(items[0].reason, Reason::ConflictBlocked);
    assert_eq!(
        items[0].headline,
        "A conflict whose sides want different behavior"
    );
    assert_eq!(items[0].next, ["reef", "conflict", "allow", "asg_1"]);
}
