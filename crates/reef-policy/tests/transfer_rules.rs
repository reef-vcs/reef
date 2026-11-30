//! R3.15's tests 1 to 11: a batch's tested evaluation takes a `[[require]]`
//! pair's newest trusted pass from the change's submitted tree when a
//! `[[transfer]]` rule allows it, and only then.

#![allow(missing_docs)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use reef_policy::input::{Change, Evidence, File, Key, Provenance, Transfer};
use reef_policy::{Decision, Evaluation, Input, Policy, RuleResult, Status};

const CI_ID: &str = "idn_00000000000000c1";
const ALICE_ID: &str = "idn_0000000000000001";
const AUTHORITY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

const POLICY: &str = r#"
version = 1

[owners]
identities = ["alice"]

[attestors.ci]
identities = ["ci-main"]
identity_kinds = ["ci"]

[[require]]
name = "checks"
kinds = ["lint", "fmt", "test"]
attestors = ["ci"]

[[transfer]]
name = "cheap"
kinds = ["lint"]

[[transfer]]
name = "format"
kinds = ["fmt"]
unchanged = ["rustfmt.toml"]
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

fn evidence(id: &str, kind: &str, result: &str, at: i64, key: Key) -> Evidence {
    Evidence {
        id: id.to_owned(),
        kind: kind.to_owned(),
        result: result.to_owned(),
        started_at: at - 10,
        finished_at: at - 5,
        added_at: at,
        key,
        ..Evidence::default()
    }
}

fn passing(id: &str, kind: &str) -> Evidence {
    evidence(id, kind, "pass", 1_000, ci())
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

fn tested(
    paths: &[&str],
    on_tested: Vec<Evidence>,
    offered: Vec<Evidence>,
    changed: &[&str],
) -> Input {
    let changed: Vec<String> = changed.iter().map(|&p| p.to_owned()).collect();
    let mut input = Input {
        change: change(paths),
        evidence: on_tested,
        ..Input::default()
    };
    "t2".clone_into(&mut input.batch.tree);
    input.transfer = Transfer {
        tree: "s1".to_owned(),
        tested_tree: "t2".to_owned(),
        changed_total: i64::try_from(changed.len()).unwrap(),
        changed,
        evidence: offered,
    };
    input
}

fn evaluation(input: &Input) -> Evaluation {
    policy(POLICY).evaluate(input)
}

fn rule<'a>(evaluation: &'a Evaluation, name: &str) -> &'a RuleResult {
    evaluation
        .rules
        .iter()
        .find(|rule| rule.name == name)
        .unwrap_or_else(|| panic!("no rule {name} in {evaluation:#?}"))
}

fn no_transfer(input: &Input) {
    let evaluation = evaluation(input);
    let checks = rule(&evaluation, "checks");
    assert_eq!(checks.status, Status::Unsatisfied, "{checks:#?}");
    assert_eq!(checks.transferred, Vec::new(), "{checks:#?}");
}

// 1.
#[test]
fn a_commuting_change_takes_the_submitted_trees_pass() {
    let input = tested(
        &["src/lib.rs"],
        vec![passing("t1", "test")],
        vec![passing("l1", "lint"), passing("f1", "fmt")],
        &[],
    );
    let evaluation = evaluation(&input);
    assert_eq!(evaluation.decision, Decision::Allow, "{evaluation:#?}");
    let checks = rule(&evaluation, "checks");
    assert_eq!(checks.status, Status::Satisfied);
    assert_eq!(
        checks
            .transferred
            .iter()
            .map(|t| (
                t.kind.as_str(),
                t.rule.as_str(),
                t.evidence_id.as_str(),
                t.tree.as_str()
            ))
            .collect::<Vec<_>>(),
        [("lint", "cheap", "l1", "s1"), ("fmt", "format", "f1", "s1")]
    );
    for id in ["l1", "f1", "t1"] {
        assert!(
            checks.evidence_ids.iter().any(|known| known == id),
            "{checks:#?}"
        );
    }
    assert_eq!(evaluation.input.evidence, 1, "{evaluation:#?}");
}

// 2.
#[test]
fn a_touched_path_that_changed_stops_every_rule() {
    for changed in ["src/lib.rs", "SRC/Lib.rs"] {
        no_transfer(&tested(
            &["src/lib.rs"],
            vec![passing("t1", "test")],
            vec![passing("l1", "lint"), passing("f1", "fmt")],
            &[changed],
        ));
    }
}

// 3.
#[test]
fn an_unchanged_path_that_moved_stops_its_rule() {
    let evaluation = evaluation(&tested(
        &["src/lib.rs"],
        vec![passing("t1", "test")],
        vec![passing("l1", "lint"), passing("f1", "fmt")],
        &["rustfmt.toml"],
    ));
    let checks = rule(&evaluation, "checks");
    assert_eq!(checks.status, Status::Unsatisfied);
    assert!(checks.missing.iter().any(|need| need.kind == "fmt"));
    assert!(checks.transferred.iter().any(|t| t.kind == "lint"));
    assert!(!checks.transferred.iter().any(|t| t.kind == "fmt"));
}

// 4.
#[test]
fn a_cut_list_transfers_nothing() {
    let mut input = tested(
        &["src/lib.rs"],
        vec![passing("t1", "test")],
        vec![passing("l1", "lint"), passing("f1", "fmt")],
        &[],
    );
    input.transfer.changed_total = 1;
    no_transfer(&input);

    let mut too_many = tested(
        &["src/lib.rs"],
        vec![passing("t1", "test")],
        vec![passing("l1", "lint")],
        &[],
    );
    too_many.transfer.changed = (0..=reef_policy::MAX_OVERLAP_PATHS)
        .map(|index| format!("p{index}"))
        .collect();
    too_many.transfer.changed_total =
        i64::try_from(too_many.transfer.changed.len()).unwrap_or(i64::MAX);
    no_transfer(&too_many);
}

// 5.
#[test]
fn the_tested_trees_verdict_wins() {
    let failed = evaluation(&tested(
        &["src/lib.rs"],
        vec![
            passing("t1", "test"),
            passing("f1", "fmt"),
            evidence("tl", "lint", "fail", 2_000, ci()),
        ],
        vec![passing("l1", "lint")],
        &[],
    ));
    let checks = rule(&failed, "checks");
    assert_eq!(checks.status, Status::Unsatisfied);
    assert_eq!(checks.failed[0].evidence_ids, ["tl"]);
    assert_eq!(checks.transferred, Vec::new());

    let passed = evaluation(&tested(
        &["src/lib.rs"],
        vec![
            passing("t1", "test"),
            passing("f1", "fmt"),
            passing("tl", "lint"),
        ],
        vec![passing("l1", "lint")],
        &[],
    ));
    let checks = rule(&passed, "checks");
    assert_eq!(checks.status, Status::Satisfied);
    assert!(checks.evidence_ids.iter().any(|id| id == "tl"));
    assert!(!checks.evidence_ids.iter().any(|id| id == "l1"));
    assert_eq!(checks.transferred, Vec::new());
}

// 6.
#[test]
fn a_fail_never_transfers() {
    let evaluation = evaluation(&tested(
        &["src/lib.rs"],
        vec![passing("t1", "test"), passing("f1", "fmt")],
        vec![
            passing("old", "lint"),
            evidence("new", "lint", "fail", 2_000, ci()),
        ],
        &[],
    ));
    let checks = rule(&evaluation, "checks");
    assert_eq!(checks.status, Status::Unsatisfied);
    assert_eq!(checks.failed, Vec::new(), "{checks:#?}");
    assert!(checks.missing.iter().any(|need| need.kind == "lint"));
    assert_eq!(checks.transferred, Vec::new());
}

// 7.
#[test]
fn untrusted_and_self_evidence_never_transfer() {
    let untrusted = evaluation(&tested(
        &["src/lib.rs"],
        vec![passing("t1", "test"), passing("f1", "fmt")],
        vec![evidence(
            "l1",
            "lint",
            "pass",
            1_000,
            key("alice", ALICE_ID, "person", "executor"),
        )],
        &[],
    ));
    let checks = rule(&untrusted, "checks");
    let lint = checks
        .missing
        .iter()
        .find(|need| need.kind == "lint")
        .expect("lint is missing");
    assert_eq!(lint.rejected, Vec::new(), "{lint:#?}");
    assert_eq!(checks.transferred, Vec::new());

    let mut self_key = ci();
    self_key.session = "ses_self".to_owned();
    let mut input = tested(
        &["src/lib.rs"],
        vec![passing("t1", "test"), passing("f1", "fmt")],
        vec![evidence("l1", "lint", "pass", 1_000, self_key.clone())],
        &[],
    );
    input.provenance = vec![Provenance {
        session: "ses_self".to_owned(),
        key: self_key,
        ..Provenance::default()
    }];
    let self_evidence = evaluation(&input);
    let checks = rule(&self_evidence, "checks");
    assert!(checks.missing.iter().any(|need| need.kind == "lint"));
    assert_eq!(checks.transferred, Vec::new());
}

// 8.
#[test]
fn only_named_kinds_transfer() {
    let evaluation = evaluation(&tested(
        &["src/lib.rs"],
        vec![passing("tl", "lint"), passing("tf", "fmt")],
        vec![evidence("tt", "test", "pass", 2_000, ci())],
        &[],
    ));
    let checks = rule(&evaluation, "checks");
    assert!(checks.missing.iter().any(|need| need.kind == "test"));
    assert_eq!(evaluation.input.evidence, 2, "{evaluation:#?}");
}

// 9.
#[test]
fn no_transfer_outside_a_tested_evaluation() {
    let paths = ["src/lib.rs"];
    let on_tested = || vec![passing("t1", "test")];
    let offered = || vec![passing("l1", "lint"), passing("f1", "fmt")];

    let mut empty = tested(&paths, on_tested(), offered(), &[]);
    empty.batch.tree.clear();
    no_transfer(&empty);

    let mut submitted = tested(&paths, on_tested(), offered(), &[]);
    submitted.batch.tree = "s1".to_owned();
    no_transfer(&submitted);

    let mut wrong_tree = tested(&paths, on_tested(), offered(), &[]);
    wrong_tree.transfer.tree = "other".to_owned();
    no_transfer(&wrong_tree);

    let mut wrong_tested = tested(&paths, on_tested(), offered(), &[]);
    wrong_tested.transfer.tested_tree = "other".to_owned();
    no_transfer(&wrong_tested);
}

// 10.
#[test]
fn a_when_that_is_false_or_errors_transfers_nothing() {
    let false_policy = POLICY.replace(
        "name = \"cheap\"\nkinds = [\"lint\"]",
        "name = \"cheap\"\nkinds = [\"lint\"]\nwhen = 'false'",
    );
    let input = tested(
        &["src/lib.rs"],
        vec![passing("t1", "test")],
        vec![passing("l1", "lint"), passing("f1", "fmt")],
        &[],
    );
    let disabled = policy(&false_policy).evaluate(&input);
    let checks = rule(&disabled, "checks");
    assert!(checks.missing.iter().any(|need| need.kind == "lint"));

    let error_policy = POLICY.replace(
        "name = \"cheap\"\nkinds = [\"lint\"]",
        "name = \"cheap\"\nkinds = [\"lint\"]\nwhen = 'change.files[5].size > 0'",
    );
    let evaluation = policy(&error_policy).evaluate(&input);
    let checks = rule(&evaluation, "checks");
    assert!(checks.missing.iter().any(|need| need.kind == "lint"));
    assert!(
        evaluation
            .diagnostics
            .iter()
            .any(|diagnostic| { diagnostic.rule == "cheap" && diagnostic.field == "when" }),
        "{:#?}",
        evaluation.diagnostics
    );
}

// 11.
#[test]
fn transferred_objects_are_marked() {
    let untrusting = POLICY.replace(
        "identities = [\"ci-main\"]\nidentity_kinds = [\"ci\"]",
        "identities = [\"ci-main\"]\nidentity_kinds = [\"ci\"]\nwhen = 'e.transferred_from == \"\"'",
    );
    let input = tested(
        &["src/lib.rs"],
        vec![passing("t1", "test"), passing("f1", "fmt")],
        vec![passing("l1", "lint")],
        &[],
    );
    let untrusted = policy(&untrusting).evaluate(&input);
    let checks = rule(&untrusted, "checks");
    assert!(checks.missing.iter().any(|need| need.kind == "lint"));
    assert_eq!(checks.transferred, Vec::new());

    let counting = POLICY.replace(
        "[[transfer]]\nname = \"cheap\"",
        "[[rule]]\nname = \"marked\"\nexpr = 'evidence.filter(e, e.transferred_from != \"\").size() == 1'\n\n[[transfer]]\nname = \"cheap\"",
    );
    let evaluation = policy(&counting).evaluate(&input);
    assert_eq!(rule(&evaluation, "marked").status, Status::Satisfied);

    let mut spoofed = passing("l1", "lint");
    spoofed.transferred_from = "x".to_owned();
    let direct = tested(
        &["src/lib.rs"],
        vec![spoofed, passing("t1", "test"), passing("f1", "fmt")],
        Vec::new(),
        &[],
    );
    let direct = policy(POLICY).evaluate(&direct);
    let checks = rule(&direct, "checks");
    assert_eq!(checks.status, Status::Satisfied);
    assert_eq!(checks.transferred, Vec::new());
}
