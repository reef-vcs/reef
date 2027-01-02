//! What only a migration's record says may block and never satisfies (ADR 0128 decision 16):
//! the evaluator judges such an input twice and keeps the stricter answer in every part.

#![allow(clippy::unwrap_used, reason = "test code")]

use reef_policy::input::{Change, Evidence, Provenance};
use reef_policy::{Decision, Input, Policy, RuleResult, Status, evaluated_twice};

const POLICY: &str = r#"
version = 1

[owners]
identities = ["alice"]

[[forbid]]
name = "generated"
paths = ["**"]
when = 'provenance.exists(p, p.commit == change.commit)'

[[signoff]]
name = "after-a-failure"
paths = ["**"]
identities = ["alice"]
when = 'evidence.exists(e, e.result == "fail")'

[[signoff]]
name = "unless-a-failure"
paths = ["**"]
identities = ["alice"]
when = '!evidence.exists(e, e.result == "fail")'

[[rule]]
name = "reviewed"
expr = 'evidence.exists(e, e.kind == "review")'

[[rule]]
name = "recorded"
expr = 'provenance.exists(p, p.commit == change.commit)'
"#;

fn evidence(id: &str, kind: &str, result: &str, record_only: bool) -> Evidence {
    Evidence {
        id: id.to_owned(),
        kind: kind.to_owned(),
        result: result.to_owned(),
        record_only,
        ..Evidence::default()
    }
}

fn input(evidence: Vec<Evidence>) -> Input {
    Input {
        change: Change {
            id: "k".to_owned(),
            commit: "now".to_owned(),
            tree: "t".to_owned(),
            paths: vec!["a.txt".to_owned()],
            description: "a change".to_owned(),
            ..Change::default()
        },
        evidence,
        ..Input::default()
    }
}

fn policy() -> Policy {
    Policy::load(POLICY.as_bytes()).unwrap()
}

fn rule<'a>(rules: &'a [RuleResult], name: &str) -> &'a RuleResult {
    rules.iter().find(|rule| rule.name == name).unwrap()
}

#[test]
fn a_record_only_result_is_judged_both_ways_and_the_stricter_answer_stands() {
    let failed = "f".repeat(64);
    let evaluation = policy().evaluate(&input(vec![
        evidence(&failed, "review", "fail", true),
        // Never added by the daemon, and dropped here as well.
        evidence("passed", "lint", "pass", true),
    ]));
    assert_eq!(evaluation.decision, Decision::Block);
    // Asked for because the result is there in one judgment.
    let after = rule(&evaluation.rules, "after-a-failure");
    assert_eq!(after.status, Status::Unsatisfied, "{after:?}");
    assert!(after.message.contains("record-only"), "{}", after.message);
    assert!(after.message.contains(&failed[..12]), "{}", after.message);
    // Asked for because it is not there in the other.
    let unless = rule(&evaluation.rules, "unless-a-failure");
    assert_eq!(unless.status, Status::Unsatisfied, "{unless:?}");
    assert!(
        !unless.message.contains("record-only"),
        "{}",
        unless.message
    );
    // A condition its presence would satisfy is not satisfied by it.
    let reviewed = rule(&evaluation.rules, "reviewed");
    assert_eq!(reviewed.status, Status::Unsatisfied, "{reviewed:?}");
    assert_eq!(evaluation.input.evidence, 1, "the record-only pass is gone");
}

#[test]
fn a_record_only_commit_name_can_refuse_and_never_satisfies() {
    let mut judged = input(Vec::new());
    judged.provenance = vec![Provenance {
        id: "p".repeat(64),
        commit: "old".to_owned(),
        recorded_commit: "now".to_owned(),
        ..Provenance::default()
    }];
    let evaluation = policy().evaluate(&judged);
    assert_eq!(
        rule(&evaluation.rules, "generated").status,
        Status::Unsatisfied,
        "the forbid holds by the record's name"
    );
    let recorded = rule(&evaluation.rules, "recorded");
    assert_eq!(recorded.status, Status::Unsatisfied, "{recorded:?}");
    let generated = rule(&evaluation.rules, "generated");
    assert!(
        generated.message.contains("record-only provenance record"),
        "{}",
        generated.message
    );
}

/// The count of evaluations, for an input that a repository never migrated can give.
#[test]
fn an_input_with_nothing_record_only_is_judged_once() {
    let before = evaluated_twice();
    let judged = input(vec![evidence("one", "review", "fail", false)]);
    let evaluation = policy().evaluate(&judged);
    policy().priority(&judged);
    assert_eq!(evaluated_twice(), before);
    assert_eq!(
        rule(&evaluation.rules, "reviewed").status,
        Status::Satisfied
    );
    // The marks are not part of such an input, so neither is their cost.
    let json = serde_json::to_string(&judged).unwrap();
    assert!(!json.contains("record_only"), "{json}");
    assert!(!json.contains("recorded_commit"), "{json}");
}
