//! R3.22's tests 12 to 14: a behavioral diff counts only against the
//! evaluation's base, other kinds ignore it, and the static check knows
//! `e.behavior`.

#![allow(missing_docs)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use reef_policy::input::{Behavior, Change, Evidence, Key};
use reef_policy::{Decision, Evaluation, Input, Policy, RuleResult, Status};

const CI_ID: &str = "idn_00000000000000c1";
const AUTHORITY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const KIND: &str = reef_policy::BEHAVIORAL_DIFF;

const POLICY: &str = r#"
version = 1

[owners]
identities = ["alice"]

[attestors.ci]
identities = ["ci-main"]
identity_kinds = ["ci"]

[[require]]
name = "behavior"
kinds = ["behavioral-diff", "test"]
attestors = ["ci"]
"#;

fn policy(body: &str) -> Policy {
    Policy::load(body.as_bytes()).unwrap_or_else(|errors| panic!("{body}\n{errors:#?}"))
}

fn ci() -> Key {
    Key {
        id: "key-ci-main-executor".to_owned(),
        status: "bound".to_owned(),
        identity: "ci-main".to_owned(),
        identity_id: CI_ID.to_owned(),
        identity_kind: "ci".to_owned(),
        actor: "executor".to_owned(),
        session: "ses_ci-main".to_owned(),
        presence: "none".to_owned(),
        custody: "client".to_owned(),
        authority: AUTHORITY.to_owned(),
        issuer_kind: "reef-daemon".to_owned(),
        ..Key::default()
    }
}

/// A `kind` pass witnessed at `at`, a behavioral diff against `base`.
fn pass(id: &str, kind: &str, at: i64, base: &str) -> Evidence {
    Evidence {
        id: id.to_owned(),
        kind: kind.to_owned(),
        result: "pass".to_owned(),
        started_at: at - 10,
        finished_at: at - 5,
        added_at: at,
        key: ci(),
        behavior: Behavior {
            base_tree: base.to_owned(),
            tests: 3,
            base_tests: 3,
            unchanged: 3,
            ..Behavior::default()
        },
        ..Evidence::default()
    }
}

fn input(behavior_base: &str, evidence: Vec<Evidence>) -> Input {
    Input {
        change: Change {
            id: "c0ffee".to_owned(),
            commit: "1111".to_owned(),
            tree: "s1".to_owned(),
            paths: vec!["lib.rs".to_owned()],
            ..Change::default()
        },
        evidence,
        behavior_base: behavior_base.to_owned(),
        ..Input::default()
    }
}

fn rule<'a>(evaluation: &'a Evaluation, name: &str) -> &'a RuleResult {
    evaluation
        .rules
        .iter()
        .find(|rule| rule.name == name)
        .unwrap_or_else(|| panic!("no rule {name} in {evaluation:#?}"))
}

fn kinds_missing(result: &RuleResult) -> Vec<&str> {
    result
        .missing
        .iter()
        .map(|need| need.kind.as_str())
        .collect()
}

// 12.
#[test]
fn a_diff_counts_only_against_the_evaluation_base() {
    let test = pass("t", "test", 1_000, "");
    let other = pass("other", KIND, 2_000, "b2");
    let evaluation = policy(POLICY).evaluate(&input("b1", vec![test.clone(), other.clone()]));
    assert_eq!(evaluation.decision, Decision::Block, "{evaluation:#?}");
    let behavior = rule(&evaluation, "behavior");
    assert_eq!(kinds_missing(behavior), [KIND]);
    let rejected = &behavior.missing[0].rejected;
    assert_eq!(rejected.len(), 1, "{rejected:#?}");
    assert_eq!(rejected[0].evidence_id, "other");
    assert_eq!(rejected[0].why, "other_base");

    let right = pass("right", KIND, 1_500, "b1");
    let evaluation = policy(POLICY).evaluate(&input("b1", vec![test.clone(), other, right]));
    assert_eq!(evaluation.decision, Decision::Allow, "{evaluation:#?}");
    let behavior = rule(&evaluation, "behavior");
    assert_eq!(behavior.status, Status::Satisfied);
    assert!(behavior.evidence_ids.contains(&"right".to_owned()));

    let evaluation = policy(POLICY).evaluate(&input("", vec![test, pass("b", KIND, 3_000, "b1")]));
    assert_eq!(evaluation.decision, Decision::Block, "{evaluation:#?}");
    assert_eq!(kinds_missing(rule(&evaluation, "behavior")), [KIND]);
    let diagnostic = evaluation
        .diagnostics
        .iter()
        .find(|d| d.rule == "behavior" && d.field == KIND)
        .unwrap_or_else(|| panic!("no diagnostic: {:#?}", evaluation.diagnostics));
    assert!(
        diagnostic.message.contains("single parent"),
        "{diagnostic:#?}"
    );
}

// 13.
#[test]
fn other_kinds_ignore_the_base() {
    let only_test = r#"
version = 1

[owners]
identities = ["alice"]

[attestors.ci]
identities = ["ci-main"]
identity_kinds = ["ci"]

[[require]]
name = "tests"
kinds = ["test"]
attestors = ["ci"]
"#;
    for base in ["", "b1"] {
        let evaluation =
            policy(only_test).evaluate(&input(base, vec![pass("t", "test", 1_000, "")]));
        assert_eq!(evaluation.decision, Decision::Allow, "{evaluation:#?}");
        assert!(
            evaluation.diagnostics.is_empty(),
            "{:#?}",
            evaluation.diagnostics
        );
    }
}

// 14.
#[test]
fn the_static_check_knows_behavior() {
    let with = |expr: &str| format!("{POLICY}\n[[rule]]\nname = \"counts\"\nexpr = '{expr}'\n");
    policy(&with(
        "evidence.all(e, e.kind != \"behavioral-diff\" || e.behavior.removed == 0)",
    ));
    let errors =
        Policy::load(with("evidence.all(e, e.behavior.nope == 0)").as_bytes()).unwrap_err();
    assert!(
        errors.iter().any(|d| d.message.contains("no field `nope`")),
        "{errors:#?}"
    );
}

// Review finding 3: CEL sees a behavioral diff only against the
// evaluation's base, so a rule over the counts cannot be met by a diff
// against a base the requester chose.
#[test]
fn cel_sees_only_a_diff_against_the_base() {
    let body = format!(
        "{POLICY}\n[[rule]]\nname = \"kept\"\nexpr = 'evidence.exists(e, e.kind == \"behavioral-diff\" && e.behavior.removed == 0)'\n"
    );
    let kept = |input: &Input| rule(&policy(&body).evaluate(input), "kept").status;
    let elsewhere = input("b1", vec![pass("other", KIND, 1_000, "b2")]);
    assert_eq!(kept(&elsewhere), Status::Unsatisfied);
    let here = input("b1", vec![pass("right", KIND, 1_000, "b1")]);
    assert_eq!(kept(&here), Status::Satisfied);
    let no_base = input("", vec![pass("any", KIND, 1_000, "b1")]);
    assert_eq!(kept(&no_base), Status::Unsatisfied);
}

// Review finding 1: a merge has no base, so nothing counts for it. The
// docs' merge recipe scopes the rule and asks a person instead, so a change
// shaped as a merge never lands on nobody's word.
#[test]
fn a_merge_under_the_recipe_needs_a_person() {
    let recipe = POLICY.replace(
        "attestors = [\"ci\"]\n",
        "attestors = [\"ci\"]\nwhen = 'size(change.parents) == 1'\n",
    ) + "\n[[signoff]]\nname = \"no-behavior-base\"\npaths = [\"**\"]\nwhen = 'size(change.parents) != 1'\nidentities = [\"alice\"]\n";
    let mut merge = input("", vec![pass("t", "test", 1_000, "")]);
    merge.change.parents = vec!["p1".to_owned(), "p2".to_owned()];
    let evaluation = policy(&recipe).evaluate(&merge);
    assert_eq!(evaluation.decision, Decision::Block, "{evaluation:#?}");
    assert_eq!(rule(&evaluation, "behavior").status, Status::NotApplicable);
    assert_eq!(
        rule(&evaluation, "no-behavior-base").status,
        Status::Unsatisfied
    );

    let mut single = input("b1", vec![pass("t", "test", 1_000, "")]);
    single.change.parents = vec!["p1".to_owned()];
    let evaluation = policy(&recipe).evaluate(&single);
    assert_eq!(kinds_missing(rule(&evaluation, "behavior")), [KIND]);
    assert_eq!(
        rule(&evaluation, "no-behavior-base").status,
        Status::NotApplicable
    );

    // A person's sign-off lands the merge.
    let alice = Key {
        id: "key-alice-human".to_owned(),
        identity: "alice".to_owned(),
        identity_id: "idn_00000000000000a1".to_owned(),
        identity_kind: "person".to_owned(),
        actor: "human".to_owned(),
        session: "ses_alice".to_owned(),
        ..ci()
    };
    let signed = Evidence {
        id: "s1".to_owned(),
        kind: "signoff".to_owned(),
        key: alice,
        ..pass("s1", "signoff", 2_000, "")
    };
    merge.evidence.push(signed);
    let evaluation = policy(&recipe).evaluate(&merge);
    assert_eq!(evaluation.decision, Decision::Allow, "{evaluation:#?}");

    // A change on the root, or on a conflicted parent, has one parent and no
    // base: the rule applies and nothing counts, so it stays blocked.
    let mut rootless = input("", vec![pass("d", KIND, 1_000, "b1")]);
    rootless.change.parents = vec!["root".to_owned()];
    let evaluation = policy(&recipe).evaluate(&rootless);
    assert_eq!(evaluation.decision, Decision::Block, "{evaluation:#?}");
    assert_eq!(rule(&evaluation, "behavior").status, Status::Unsatisfied);
    assert!(
        evaluation
            .diagnostics
            .iter()
            .any(|d| d.rule == "behavior" && d.field == KIND),
        "{:#?}",
        evaluation.diagnostics
    );
}
