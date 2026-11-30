//! R3.19's tests 1 to 9: a `[targets]` kind needs a verdict for each target
//! of the judged tree, per-target passes compose, a whole-check verdict
//! stands for every target, and an unusable set requires the whole check.

#![allow(missing_docs)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use reef_policy::input::{Change, Evidence, File, Key, TargetSet, Transfer};
use reef_policy::{Decision, Evaluation, Input, Policy, RuleResult, Status};

const CI_ID: &str = "idn_00000000000000c1";
const AUTHORITY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

const POLICY: &str = r#"
version = 1

[owners]
identities = ["alice"]

[attestors.ci]
identities = ["ci-main"]
identity_kinds = ["ci"]

[targets]
test = ["crates/*/Cargo.toml"]

[[require]]
name = "checks"
kinds = ["test", "lint"]
attestors = ["ci"]
"#;

const LISTED: &str = r#"
version = 1

[owners]
identities = ["alice"]

[attestors.ci]
identities = ["ci-main"]
identity_kinds = ["ci"]

[targets]
test = ["crates/*/Cargo.toml"]

[[require]]
name = "checks"
kinds = ["test", "lint"]
attestors = ["ci"]

[[require]]
name = "listed"
kinds = ["test"]
targets = ["unit"]
attestors = ["ci"]
"#;

const TRANSFER: &str = r#"
version = 1

[owners]
identities = ["alice"]

[attestors.ci]
identities = ["ci-main"]
identity_kinds = ["ci"]

[targets]
test = ["crates/*/Cargo.toml"]

[[require]]
name = "checks"
kinds = ["test"]
attestors = ["ci"]

[[transfer]]
name = "cheap"
kinds = ["test"]
"#;

fn policy(body: &str) -> Policy {
    Policy::load(body.as_bytes()).unwrap_or_else(|errors| panic!("{body}\n{errors:#?}"))
}

fn key(identity: &str, id: &str, kind: &str, actor: &str) -> Key {
    Key {
        id: format!("key-{identity}-{actor}"),
        status: "bound".to_owned(),
        identity: identity.to_owned(),
        identity_id: id.to_owned(),
        identity_kind: kind.to_owned(),
        actor: actor.to_owned(),
        session: format!("ses_{identity}"),
        presence: "none".to_owned(),
        custody: "client".to_owned(),
        authority: AUTHORITY.to_owned(),
        issuer_kind: "reef-daemon".to_owned(),
        ..Key::default()
    }
}

fn ci() -> Key {
    key("ci-main", CI_ID, "ci", "executor")
}

fn evidence(id: &str, kind: &str, result: &str, at: i64, target: &str) -> Evidence {
    Evidence {
        id: id.to_owned(),
        kind: kind.to_owned(),
        result: result.to_owned(),
        target: target.to_owned(),
        started_at: at - 10,
        finished_at: at - 5,
        added_at: at,
        key: ci(),
        ..Evidence::default()
    }
}

fn change(paths: &[&str]) -> Change {
    Change {
        id: "c0ffee".to_owned(),
        commit: "1111".to_owned(),
        tree: "s1".to_owned(),
        paths: paths.iter().map(|&p| p.to_owned()).collect(),
        files: paths
            .iter()
            .map(|&p| File {
                path: p.to_owned(),
                status: "modified".to_owned(),
                lines_added: 1,
                size: 10,
                ..File::default()
            })
            .collect(),
        lines_added: i64::try_from(paths.len()).unwrap(),
        ..Change::default()
    }
}

fn input(evidence: Vec<Evidence>) -> Input {
    Input {
        change: change(&["crates/a/lib.rs"]),
        evidence,
        ..Input::default()
    }
}

fn with_targets(mut input: Input, targets: &[&str]) -> Input {
    input.targets.push(TargetSet {
        kind: "test".to_owned(),
        patterns: vec!["crates/*/Cargo.toml".to_owned()],
        targets: targets.iter().map(|&t| t.to_owned()).collect(),
        cut: false,
    });
    input
}

fn evaluated(body: &str, input: &Input) -> Evaluation {
    policy(body).evaluate(input)
}

fn rule<'a>(evaluation: &'a Evaluation, name: &str) -> &'a RuleResult {
    evaluation
        .rules
        .iter()
        .find(|rule| rule.name == name)
        .unwrap_or_else(|| panic!("no rule {name} in {evaluation:#?}"))
}

fn targets_of(needs: &[reef_policy::Need]) -> Vec<(&str, &str)> {
    needs
        .iter()
        .map(|need| (need.kind.as_str(), need.target.as_str()))
        .collect()
}

// 1.
#[test]
fn a_kind_with_targets_needs_each_target_on_the_tree() {
    let input = with_targets(input(Vec::new()), &["crates/a", "crates/b"]);
    let evaluation = evaluated(POLICY, &input);
    assert_eq!(evaluation.decision, Decision::Block, "{evaluation:#?}");
    let checks = rule(&evaluation, "checks");
    assert_eq!(checks.status, Status::Unsatisfied);
    assert_eq!(
        targets_of(&checks.missing),
        [("test", "crates/a"), ("test", "crates/b"), ("lint", "")]
    );
    assert!(
        evaluation
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.rule != "targets"),
        "{:#?}",
        evaluation.diagnostics
    );
}

// 2.
#[test]
fn per_target_passes_compose() {
    let input = with_targets(
        input(vec![
            evidence("a", "test", "pass", 1_000, "crates/a"),
            evidence("b", "test", "pass", 2_000, "crates/b"),
            evidence("l", "lint", "pass", 1_000, ""),
        ]),
        &["crates/a", "crates/b"],
    );
    let evaluation = evaluated(POLICY, &input);
    assert_eq!(evaluation.decision, Decision::Allow, "{evaluation:#?}");
    let checks = rule(&evaluation, "checks");
    assert_eq!(checks.status, Status::Satisfied);
    let mut ids = checks.evidence_ids.clone();
    ids.sort();
    assert_eq!(ids, ["a", "b", "l"]);
}

// 3.
#[test]
fn a_whole_check_verdict_stands_for_each_target() {
    let targets = ["crates/a", "crates/b"];
    let whole = with_targets(
        input(vec![
            evidence("whole", "test", "pass", 1_000, ""),
            evidence("l", "lint", "pass", 1_000, ""),
        ]),
        &targets,
    );
    let evaluation = evaluated(POLICY, &whole);
    assert_eq!(evaluation.decision, Decision::Allow, "{evaluation:#?}");
    let checks = rule(&evaluation, "checks");
    assert_eq!(
        checks
            .evidence_ids
            .iter()
            .filter(|id| id.as_str() == "whole")
            .count(),
        1
    );

    // A newer per-target fail decides that target.
    let overridden = with_targets(
        input(vec![
            evidence("whole", "test", "pass", 1_000, ""),
            evidence("fail-a", "test", "fail", 2_000, "crates/a"),
            evidence("l", "lint", "pass", 1_000, ""),
        ]),
        &targets,
    );
    let evaluation = evaluated(POLICY, &overridden);
    assert_eq!(evaluation.decision, Decision::Block, "{evaluation:#?}");
    let checks = rule(&evaluation, "checks");
    assert_eq!(targets_of(&checks.failed), [("test", "crates/a")]);
    assert_eq!(checks.failed[0].evidence_ids, ["fail-a"]);

    // A whole-check fail is one failed need, not one per target.
    let whole_fail = with_targets(
        input(vec![
            evidence("whole-fail", "test", "fail", 2_000, ""),
            evidence("l", "lint", "pass", 1_000, ""),
        ]),
        &targets,
    );
    let evaluation = evaluated(POLICY, &whole_fail);
    let checks = rule(&evaluation, "checks");
    assert_eq!(targets_of(&checks.failed), [("test", "")]);
    assert_eq!(checks.failed[0].evidence_ids, ["whole-fail"]);

    // A target pass newer than the whole fail leaves the one whole need.
    let newer_pass = with_targets(
        input(vec![
            evidence("whole-fail", "test", "fail", 2_000, ""),
            evidence("pass-b", "test", "pass", 3_000, "crates/b"),
            evidence("l", "lint", "pass", 1_000, ""),
        ]),
        &targets,
    );
    let evaluation = evaluated(POLICY, &newer_pass);
    let checks = rule(&evaluation, "checks");
    assert_eq!(targets_of(&checks.failed), [("test", "")]);
    assert_eq!(checks.failed[0].evidence_ids, ["whole-fail"]);
}

// 4.
#[test]
fn listed_targets_take_a_whole_verdict_too() {
    let input = with_targets(
        input(vec![
            evidence("whole", "test", "pass", 1_000, ""),
            evidence("l", "lint", "pass", 1_000, ""),
        ]),
        &["crates/a", "crates/b"],
    );
    let evaluation = evaluated(LISTED, &input);
    assert_eq!(evaluation.decision, Decision::Allow, "{evaluation:#?}");
    let listed = rule(&evaluation, "listed");
    assert_eq!(listed.status, Status::Satisfied);
    assert_eq!(listed.evidence_ids, ["whole"]);
    assert_eq!(listed.missing, []);
    assert_eq!(listed.failed, []);
}

// 5.
#[test]
fn an_unusable_set_requires_the_whole_check() {
    let cases: Vec<(Input, &str)> = vec![
        (
            input(Vec::new()),
            "the input has no target set for its patterns",
        ),
        (
            {
                let mut input = input(Vec::new());
                input.targets.push(TargetSet {
                    kind: "test".to_owned(),
                    patterns: vec!["other/*".to_owned()],
                    targets: vec!["crates/a".to_owned()],
                    cut: false,
                });
                input
            },
            "the input has no target set for its patterns",
        ),
        (
            {
                let mut input = input(Vec::new());
                input.targets.push(TargetSet {
                    kind: "test".to_owned(),
                    patterns: vec!["crates/*/Cargo.toml".to_owned()],
                    targets: vec!["crates/a".to_owned()],
                    cut: true,
                });
                input
            },
            "more targets on this tree than Reef reads",
        ),
        (
            with_targets(input(Vec::new()), &[]),
            "no file on this tree matches [targets] test",
        ),
        (
            {
                let mut input = with_targets(input(Vec::new()), &[]);
                input.targets[0].targets = (0..=1_000)
                    .map(|index| format!("crates/c{index}"))
                    .collect();
                input
            },
            "more targets on this tree than Reef reads",
        ),
    ];
    for (input, wanted) in cases {
        let evaluation = evaluated(POLICY, &input);
        assert_eq!(evaluation.decision, Decision::Block);
        let checks = rule(&evaluation, "checks");
        assert!(
            targets_of(&checks.missing).contains(&("test", "")),
            "{checks:#?}"
        );
        let diagnostic = evaluation
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.rule == "targets" && diagnostic.field == "test")
            .unwrap_or_else(|| panic!("no targets diagnostic in {evaluation:#?}"));
        assert!(
            diagnostic.message.contains(wanted),
            "{wanted:?} in {diagnostic:?}"
        );
    }
}

// 6.
#[test]
fn without_a_set_targets_never_make_a_whole_check() {
    let input = input(vec![
        evidence("a", "lint", "pass", 1_000, "crates/a"),
        evidence("b", "lint", "pass", 2_000, "crates/b"),
    ]);
    let evaluation = evaluated(POLICY, &input);
    let checks = rule(&evaluation, "checks");
    assert!(
        targets_of(&checks.missing).contains(&("lint", "")),
        "{checks:#?}"
    );
}

// 7.
#[test]
fn finer_objects_count_for_nothing() {
    let input = with_targets(
        input(vec![
            evidence("clippy", "test", "fail", 1_000, "crates/a#clippy"),
            evidence(
                "test",
                "test",
                "fail",
                2_000,
                "crates/a/parser::tests::empty",
            ),
        ]),
        &["crates/a"],
    );
    let evaluation = evaluated(POLICY, &input);
    let checks = rule(&evaluation, "checks");
    assert!(
        targets_of(&checks.missing).contains(&("test", "crates/a")),
        "{checks:#?}"
    );
    assert!(
        !targets_of(&checks.failed).contains(&("test", "crates/a")),
        "{checks:#?}"
    );
}

// 8.
#[test]
fn the_message_lists_ten() {
    let targets: Vec<String> = (0..30).map(|index| format!("crates/c{index:02}")).collect();
    let input = with_targets(
        input(Vec::new()),
        &targets.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    let evaluation = evaluated(POLICY, &input);
    let checks = rule(&evaluation, "checks");
    assert_eq!(checks.missing.len(), 31);
    assert!(
        checks.message.contains(", and 21 more from ci"),
        "{}",
        checks.message
    );
    assert_eq!(checks.message.matches("crates/").count(), 10);
}

// 9.
#[test]
fn a_whole_pass_transfers_once() {
    let mut input = Input {
        change: change(&["src/lib.rs"]),
        ..Input::default()
    };
    "t2".clone_into(&mut input.batch.tree);
    input.transfer = Transfer {
        tree: "s1".to_owned(),
        tested_tree: "t2".to_owned(),
        evidence: vec![evidence("whole", "test", "pass", 1_000, "")],
        ..Transfer::default()
    };
    input.targets.push(TargetSet {
        kind: "test".to_owned(),
        patterns: vec!["crates/*/Cargo.toml".to_owned()],
        targets: vec!["crates/a".to_owned(), "crates/b".to_owned()],
        cut: false,
    });
    let evaluation = evaluated(TRANSFER, &input);
    assert_eq!(evaluation.decision, Decision::Allow, "{evaluation:#?}");
    let checks = rule(&evaluation, "checks");
    assert_eq!(checks.status, Status::Satisfied);
    assert_eq!(checks.transferred.len(), 1);
    assert_eq!(checks.transferred[0].target, "");
    assert_eq!(checks.transferred[0].evidence_id, "whole");
    assert_eq!(checks.evidence_ids, ["whole"]);
}
