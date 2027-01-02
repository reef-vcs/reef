//! R3.18: `[[transfer]]` rules with `from = "unaffected"` in the evaluator.

#![allow(missing_docs)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::fmt::Write as _;

use reef_policy::input::{
    Cached, CachedSymbols, Caller, Change, Evidence, File, Key, Provenance, TargetSet, Transfer,
};
use reef_policy::{
    AffectedTarget, Decision, Evaluation, Input, Policy, RuleResult, Selection, Transferred,
};

const CI_ID: &str = "idn_00000000000000c1";
const AUTHORITY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn policy_with(extra: &str, uses: &str) -> Policy {
    let body = format!(
        r#"
version = 1

[owners]
identities = ["alice"]

[attestors.ci]
identities = ["ci-main"]
identity_kinds = ["ci"]

[targets]
test = ["crates/*/Cargo.toml"]

[[require]]
name = "tests"
kinds = ["test"]
attestors = ["ci"]

[[transfer]]
name = "unaffected-crates"
from = "unaffected"
kinds = ["test"]
{extra}
{uses}
"#
    );
    Policy::load(body.as_bytes()).unwrap_or_else(|errors| panic!("{body}\n{errors:#?}"))
}

fn policy() -> Policy {
    policy_with("", "[transfer.uses]\n\"crates/*\" = []")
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

fn evidence(id: &str, kind: &str, target: &str, result: &str, at: i64) -> Evidence {
    Evidence {
        id: id.to_owned(),
        kind: kind.to_owned(),
        target: target.to_owned(),
        result: result.to_owned(),
        started_at: at - 10,
        finished_at: at - 5,
        added_at: at,
        key: key("ci-main", CI_ID, "ci", "executor"),
        ..Evidence::default()
    }
}

fn check(id: &str, target: &str, result: &str, at: i64) -> Evidence {
    evidence(id, "test", target, result, at)
}

fn passing(id: &str, target: &str) -> Evidence {
    check(id, target, "pass", 1_000)
}

fn passing_each() -> Vec<Evidence> {
    vec![
        passing("ta", "crates/a"),
        passing("tb", "crates/b"),
        passing("tc", "crates/c"),
    ]
}

fn passing_whole() -> Evidence {
    passing("whole", "")
}

fn evidence_at(id: &str, kind: &str, target: &str) -> Evidence {
    evidence(id, kind, target, "pass", 1_000)
}

fn change(paths: &[&str]) -> Change {
    Change {
        id: "c0ffee".to_owned(),
        commit: "k2".to_owned(),
        tree: "c2".to_owned(),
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

fn cached(changed: &[&str], evidence: Vec<Evidence>) -> Cached {
    Cached {
        commit: "k1".to_owned(),
        tree: "c1".to_owned(),
        relation: "parent".to_owned(),
        complete: true,
        changed: changed.iter().map(|&p| p.to_owned()).collect(),
        changed_total: i64::try_from(changed.len()).unwrap(),
        symbols: CachedSymbols {
            state: "followed".to_owned(),
            callers: Vec::new(),
        },
        evidence,
        record_only: false,
    }
}

fn targets(names: &[&str]) -> TargetSet {
    TargetSet {
        kind: "test".to_owned(),
        patterns: vec!["crates/*/Cargo.toml".to_owned()],
        targets: names.iter().map(|&n| n.to_owned()).collect(),
        cut: false,
    }
}

fn scene(paths: &[&str], cached: Cached) -> Input {
    Input {
        change: change(paths),
        cached: vec![cached],
        targets: vec![targets(&["crates/a", "crates/b", "crates/c"])],
        ..Input::default()
    }
}

fn evaluate(policy: &Policy, input: &Input) -> Evaluation {
    policy.evaluate(input)
}

fn rule<'a>(evaluation: &'a Evaluation, name: &str) -> &'a RuleResult {
    evaluation
        .rules
        .iter()
        .find(|rule| rule.name == name)
        .unwrap_or_else(|| panic!("no rule {name} in {evaluation:#?}"))
}

fn selection(evaluation: &Evaluation) -> &Selection {
    evaluation
        .cached
        .first()
        .and_then(|tree| tree.selections.first())
        .unwrap_or_else(|| panic!("no selection in {evaluation:#?}"))
}

fn transferred(result: &RuleResult) -> Vec<(&str, &str, &str, &str)> {
    result
        .transferred
        .iter()
        .map(
            |Transferred {
                 kind,
                 target,
                 from,
                 relation,
                 ..
             }| {
                (
                    kind.as_str(),
                    target.as_str(),
                    from.as_str(),
                    relation.as_str(),
                )
            },
        )
        .collect()
}

fn missing(result: &RuleResult) -> Vec<(&str, &str)> {
    result
        .missing
        .iter()
        .map(|need| (need.kind.as_str(), need.target.as_str()))
        .collect()
}

fn affected(selection: &Selection) -> Vec<(&str, &str, &str)> {
    selection
        .affected
        .iter()
        .map(|AffectedTarget { target, why, via }| (target.as_str(), why.as_str(), via.as_str()))
        .collect()
}

fn diagnostic<'a>(evaluation: &'a Evaluation, rule: &str, field: &str) -> Vec<&'a str> {
    evaluation
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.rule == rule && diagnostic.field == field)
        .map(|diagnostic| diagnostic.message.as_str())
        .collect()
}

fn loads(body: &str) -> Policy {
    Policy::load(body.as_bytes()).unwrap_or_else(|errors| panic!("{body}\n{errors:#?}"))
}

fn errors(body: &str) -> Vec<(String, String, String)> {
    Policy::load(body.as_bytes())
        .unwrap_err()
        .into_iter()
        .map(|error| (error.rule, error.field, error.message))
        .collect()
}

const BODY: &str = r#"
version = 1

[owners]
identities = ["alice"]

[attestors.ci]
identities = ["ci-main"]
identity_kinds = ["ci"]

[targets]
test = ["crates/*/Cargo.toml"]

[[require]]
name = "tests"
kinds = ["test"]
attestors = ["ci"]

[[transfer]]
name = "unaffected-crates"
from = "unaffected"
kinds = ["test"]
"#;

#[test]
fn a_target_no_path_reaches_reuses_its_pass() {
    let evaluation = evaluate(
        &policy(),
        &scene(
            &["crates/a/src/lib.rs"],
            cached(&["crates/a/src/lib.rs"], passing_each()),
        ),
    );
    assert_eq!(evaluation.decision, Decision::Block, "{evaluation:#?}");
    let tests = rule(&evaluation, "tests");
    assert_eq!(missing(tests), [("test", "crates/a")]);
    assert_eq!(
        transferred(tests),
        [
            ("test", "crates/b", "unaffected", "parent"),
            ("test", "crates/c", "unaffected", "parent")
        ]
    );
    assert_eq!(tests.transferred[0].tree, "c1");
    assert_eq!(tests.transferred[0].commit, "k1");
    assert_eq!(tests.transferred[0].rule, "unaffected-crates");
    let selection = selection(&evaluation);
    assert_eq!(selection.targets_total, 3);
    assert_eq!(
        affected(selection),
        [("crates/a", "path", "crates/a/src/lib.rs")]
    );
    assert_eq!(selection.affected_total, 1);
    assert_eq!(selection.reused, 2);
    assert_eq!(selection.mode, "enforce");
    assert_eq!(evaluation.input.evidence, 0);
    assert_eq!(evaluation.cached.len(), 1);
    assert_eq!(evaluation.cached[0].relation, "parent");
}

#[test]
fn uses_closes_over_dependents() {
    let uses = "[transfer.uses]\n\"crates/a\" = []\n\"crates/b\" = [\"crates/a\"]\n\"crates/c\" = [\"crates/b\"]";
    let policy = policy_with("", uses);
    let evaluation = evaluate(
        &policy,
        &scene(
            &["crates/a/src/lib.rs"],
            cached(&["crates/a/src/lib.rs"], passing_each()),
        ),
    );
    let tests = rule(&evaluation, "tests");
    assert_eq!(missing(tests).len(), 3, "{tests:#?}");
    assert_eq!(
        affected(selection(&evaluation)),
        [
            ("crates/a", "path", "crates/a/src/lib.rs"),
            ("crates/b", "uses", "crates/a"),
            ("crates/c", "uses", "crates/b")
        ]
    );
    assert_eq!(selection(&evaluation).reused, 0);

    // A change in the top of the chain reaches down no further: a and b are
    // unaffected, and both are reused.
    let evaluation = evaluate(
        &policy,
        &scene(
            &["crates/c/src/lib.rs"],
            cached(&["crates/c/src/lib.rs"], passing_each()),
        ),
    );
    let tests = rule(&evaluation, "tests");
    assert_eq!(missing(tests), [("test", "crates/c")]);
    assert_eq!(
        transferred(tests),
        [
            ("test", "crates/a", "unaffected", "parent"),
            ("test", "crates/b", "unaffected", "parent")
        ]
    );
}

#[test]
fn a_target_no_key_matches_uses_every_target() {
    let policy = policy_with("", "[transfer.uses]\n\"crates/a\" = []");
    let evaluation = evaluate(
        &policy,
        &scene(
            &["crates/b/src/lib.rs"],
            cached(&["crates/b/src/lib.rs"], passing_each()),
        ),
    );
    let tests = rule(&evaluation, "tests");
    assert_eq!(missing(tests), [("test", "crates/b"), ("test", "crates/c")]);
    assert_eq!(
        transferred(tests),
        [("test", "crates/a", "unaffected", "parent")]
    );

    let no_table = policy_with("", "");
    let evaluation = evaluate(
        &no_table,
        &scene(
            &["crates/a/src/lib.rs"],
            cached(&["crates/a/src/lib.rs"], passing_each()),
        ),
    );
    assert_eq!(missing(rule(&evaluation, "tests")).len(), 3);
}

#[test]
fn a_caller_adds_its_target_and_warns() {
    let mut parent = cached(&["crates/b/src/lib.rs"], passing_each());
    parent.symbols.callers = vec![Caller {
        path: "crates/c/src/x.rs".to_owned(),
        name: "helper_b".to_owned(),
        defined_in: "crates/b/src/lib.rs".to_owned(),
    }];
    let evaluation = evaluate(&policy(), &scene(&["crates/b/src/lib.rs"], parent));
    let tests = rule(&evaluation, "tests");
    assert_eq!(missing(tests), [("test", "crates/b"), ("test", "crates/c")]);
    assert_eq!(
        transferred(tests),
        [("test", "crates/a", "unaffected", "parent")]
    );
    assert_eq!(
        affected(selection(&evaluation)),
        [
            ("crates/b", "path", "crates/b/src/lib.rs"),
            ("crates/c", "calls", "helper_b")
        ]
    );
    let warned = diagnostic(&evaluation, "unaffected-crates", "uses");
    assert_eq!(warned.len(), 1, "{:#?}", evaluation.diagnostics);
    assert!(
        warned[0].contains("crates/c calls helper_b"),
        "{}",
        warned[0]
    );
    assert!(warned[0].contains("crates/b"), "{}", warned[0]);

    // A table that names the edge warns about nothing.
    let declared = policy_with(
        "",
        "[transfer.uses]\n\"crates/*\" = []\n\"crates/c\" = [\"crates/b\"]",
    );
    let mut parent = cached(&["crates/b/src/lib.rs"], passing_each());
    parent.symbols.callers = vec![Caller {
        path: "crates/c/src/x.rs".to_owned(),
        name: "helper_b".to_owned(),
        defined_in: "crates/b/src/lib.rs".to_owned(),
    }];
    let evaluation = evaluate(&declared, &scene(&["crates/b/src/lib.rs"], parent));
    let warned = diagnostic(&evaluation, "unaffected-crates", "uses");
    assert_eq!(warned.len(), 0);

    // A caller in no target adds nothing.
    let mut parent = cached(&["crates/b/src/lib.rs"], passing_each());
    parent.symbols.callers = vec![Caller {
        path: "scripts/x.rs".to_owned(),
        name: "helper_b".to_owned(),
        defined_in: "crates/b/src/lib.rs".to_owned(),
    }];
    let evaluation = evaluate(&policy(), &scene(&["crates/b/src/lib.rs"], parent));
    assert!(
        affected(selection(&evaluation))
            .iter()
            .all(|(target, why, _)| *target != "crates/a" && *why != "calls")
    );
}

#[test]
#[expect(clippy::too_many_lines, reason = "one table of every full-set reason")]
fn the_full_set() {
    let cases: Vec<(&str, Cached, &str, &str)> = vec![
        (
            "unread",
            {
                let mut cached = cached(&[], passing_each());
                cached.complete = false;
                cached
            },
            "unread",
            "",
        ),
        (
            "cut",
            {
                let mut cached = cached(&["crates/a/src/lib.rs"], passing_each());
                cached.changed_total = 2;
                cached
            },
            "unread",
            "",
        ),
        (
            "unchanged",
            cached(&["Cargo.lock"], passing_each()),
            "unchanged",
            "Cargo.lock",
        ),
        (
            "outside",
            cached(&["scripts/x.sh"], passing_each()),
            "outside",
            "scripts/x.sh",
        ),
        (
            "not_indexed",
            {
                let mut cached = cached(&["crates/a/src/lib.rs"], passing_each());
                cached.symbols.state = String::new();
                cached
            },
            "not_indexed",
            "",
        ),
        (
            "disabled",
            {
                let mut cached = cached(&["crates/a/src/lib.rs"], passing_each());
                cached.symbols.state = "disabled".to_owned();
                cached
            },
            "disabled",
            "",
        ),
        (
            "too_many_files",
            {
                let mut cached = cached(&["crates/a/src/lib.rs"], passing_each());
                cached.symbols.state = "too_many_files".to_owned();
                cached
            },
            "too_many_files",
            "",
        ),
        (
            "capped",
            {
                let mut cached = cached(&["crates/a/src/lib.rs"], passing_each());
                cached.symbols.state = "capped".to_owned();
                cached
            },
            "capped",
            "",
        ),
        (
            "failed",
            {
                let mut cached = cached(&["crates/a/src/lib.rs"], passing_each());
                cached.symbols.state = "failed".to_owned();
                cached
            },
            "failed",
            "",
        ),
        (
            "short_total",
            {
                let mut cached = cached(&["crates/a/src/lib.rs"], passing_each());
                cached.changed_total = 0;
                cached
            },
            "unread",
            "",
        ),
        (
            "too_many_callers",
            {
                let mut cached = cached(&["crates/a/src/lib.rs"], passing_each());
                cached.symbols.callers = (0..=10_000)
                    .map(|n| Caller {
                        path: format!("crates/a/f{n}.rs"),
                        name: format!("f{n}"),
                        defined_in: "crates/a/src/lib.rs".to_owned(),
                    })
                    .collect();
                cached
            },
            "capped",
            "",
        ),
    ];
    for (label, parent, full, path) in cases {
        let policy = if label == "unchanged" {
            policy_with(
                "unchanged = [\"Cargo.lock\"]",
                "[transfer.uses]\n\"crates/*\" = []",
            )
        } else {
            policy()
        };
        let evaluation = evaluate(&policy, &scene(&["crates/a/src/lib.rs"], parent));
        assert_eq!(missing(rule(&evaluation, "tests")).len(), 3, "{label}");
        let selection = selection(&evaluation);
        assert_eq!(selection.full, full, "{label}");
        assert_eq!(selection.path, path, "{label}");
        assert_eq!(selection.reused, 0, "{label}");
        assert_eq!(selection.affected_total, 0, "{label}");
    }
}

#[test]
fn ignored_paths_affect_nothing() {
    let body =
        BODY.replace(
            "kinds = [\"test\"]\nattestors = [\"ci\"]",
            "kinds = [\"test\", \"lint\"]\nattestors = [\"ci\"]",
        )
        .replace(
            "from = \"unaffected\"\nkinds = [\"test\"]",
            "from = \"unaffected\"\nkinds = [\"test\", \"lint\"]\nignore = [\"**/*.md\"]",
        ) + "[transfer.uses]\n\"crates/*\" = []\n";
    let policy = loads(&body);
    let mut evidence = passing_each();
    evidence.push(evidence_at("whole-lint", "lint", ""));
    let evaluation = evaluate(
        &policy,
        &scene(
            &["docs/x.md"],
            cached(&["crates/a/README.md", "docs/x.md"], evidence.clone()),
        ),
    );
    let tests = rule(&evaluation, "tests");
    assert!(missing(tests).is_empty(), "{tests:#?}");
    assert_eq!(transferred(tests).len(), 4, "{tests:#?}");
    assert_eq!(
        tests
            .transferred
            .iter()
            .filter(|t| t.kind == "test")
            .count(),
        3
    );
    assert_eq!(
        tests
            .transferred
            .iter()
            .filter(|t| t.kind == "lint")
            .count(),
        1
    );

    // The kind with no [targets] entry is reused too: every path is ignored.
    let lint = evaluation
        .cached
        .first()
        .and_then(|tree| tree.selections.get(1))
        .unwrap();
    assert_eq!(lint.kind, "lint");
    assert_eq!(lint.full, "");

    // A path that is not ignored makes both the per-target and the whole
    // check run.
    let evaluation = evaluate(
        &policy,
        &scene(
            &["crates/a/src/lib.rs"],
            cached(&["crates/a/src/lib.rs"], evidence),
        ),
    );
    let tests = rule(&evaluation, "tests");
    assert_eq!(missing(tests), [("test", "crates/a"), ("lint", "")]);
    assert_eq!(
        evaluation.cached[0].selections[1].full, "whole",
        "{:#?}",
        evaluation.cached[0].selections
    );
}

#[test]
fn a_failure_never_reuses() {
    let policy = policy();
    let mut parent = cached(&["crates/a/src/lib.rs"], passing_each());
    parent.evidence.retain(|e| e.target != "crates/b");
    parent
        .evidence
        .push(check("tb-fail", "crates/b", "fail", 2_000));
    let evaluation = evaluate(&policy, &scene(&["crates/a/src/lib.rs"], parent));
    assert_eq!(
        missing(rule(&evaluation, "tests")),
        [("test", "crates/a"), ("test", "crates/b")]
    );

    // An older pass and a newer fail: the fail decides.
    let mut parent = cached(&["crates/a/src/lib.rs"], passing_each());
    parent.commit = "k0".to_owned();
    parent.tree = "c0".to_owned();
    parent.relation = "destination".to_owned();
    parent.evidence.retain(|e| e.target != "crates/b");
    parent
        .evidence
        .push(check("tb-fail", "crates/b", "fail", 2_000));
    let mut input = scene(
        &["crates/a/src/lib.rs"],
        cached(
            &["crates/a/src/lib.rs"],
            vec![passing("tb-old", "crates/b")],
        ),
    );
    input.cached.push(parent);
    let evaluation = evaluate(&policy, &input);
    assert!(missing(rule(&evaluation, "tests")).contains(&("test", "crates/b")));

    // A newer pass decides for reuse, from its own tree.
    let mut parent = cached(&["crates/a/src/lib.rs"], passing_each());
    parent.commit = "k0".to_owned();
    parent.tree = "c0".to_owned();
    parent.relation = "destination".to_owned();
    parent.evidence.retain(|e| e.target != "crates/b");
    parent
        .evidence
        .push(check("tb-new", "crates/b", "pass", 2_000));
    let mut input = scene(
        &["crates/a/src/lib.rs"],
        cached(
            &["crates/a/src/lib.rs"],
            vec![check("tb-old", "crates/b", "fail", 1_000)],
        ),
    );
    input.cached.push(parent);
    let evaluation = evaluate(&policy, &input);
    let tests = rule(&evaluation, "tests");
    assert_eq!(
        transferred(tests)
            .into_iter()
            .filter(|(_, target, _, _)| *target == "crates/b")
            .collect::<Vec<_>>(),
        [("test", "crates/b", "unaffected", "destination")]
    );

    // A pass and a fail at the same witness time: the fail wins.
    let mut input = scene(
        &["crates/a/src/lib.rs"],
        cached(
            &["crates/a/src/lib.rs"],
            vec![check("tb-pass", "crates/b", "pass", 2_000)],
        ),
    );
    let mut other = cached(
        &["crates/a/src/lib.rs"],
        vec![check("tb-fail", "crates/b", "fail", 2_000)],
    );
    other.commit = "k0".to_owned();
    other.tree = "c0".to_owned();
    input.cached.push(other);
    let evaluation = evaluate(&policy, &input);
    assert!(missing(rule(&evaluation, "tests")).contains(&("test", "crates/b")));
}

#[test]
fn the_judged_tree_decides() {
    let policy = policy();
    let mut input = scene(
        &["crates/a/src/lib.rs"],
        cached(&["crates/a/src/lib.rs"], passing_each()),
    );
    input.evidence = vec![passing("judged-b", "crates/b")];
    let evaluation = evaluate(&policy, &input);
    assert!(
        rule(&evaluation, "tests")
            .transferred
            .iter()
            .all(|t| t.target != "crates/b")
    );

    let mut input = scene(
        &["crates/a/src/lib.rs"],
        cached(&["crates/a/src/lib.rs"], passing_each()),
    );
    input.evidence = vec![check("judged-b-fail", "crates/b", "fail", 2_000)];
    let evaluation = evaluate(&policy, &input);
    let tests = rule(&evaluation, "tests");
    assert_eq!(tests.failed.len(), 1, "{tests:#?}");
    assert_eq!(tests.failed[0].target, "crates/b");
    let missed = diagnostic(&evaluation, "unaffected-crates", "uses");
    assert_eq!(missed.len(), 1, "{:#?}", evaluation.diagnostics);
    assert!(missed[0].contains("crates/b"), "{}", missed[0]);
    assert!(missed[0].contains("parent"), "{}", missed[0]);
    assert!(missed[0].contains("k1"), "{}", missed[0]);
}

#[test]
fn trust_is_the_requirements() {
    let policy = policy();
    let mut untrusted = passing("tb", "crates/b");
    untrusted.key = key("mallory", "idn_00000000000000ff", "ci", "executor");
    let mut parent = cached(&["crates/a/src/lib.rs"], passing_each());
    parent.evidence.retain(|e| e.target != "crates/b");
    parent.evidence.push(untrusted);
    let evaluation = evaluate(&policy, &scene(&["crates/a/src/lib.rs"], parent));
    assert_eq!(
        missing(rule(&evaluation, "tests")),
        [("test", "crates/a"), ("test", "crates/b")]
    );

    // The change's own session does not count.
    let mut own = passing("tb", "crates/b");
    own.key.session = "ses_change".to_owned();
    let mut input = scene(
        &["crates/a/src/lib.rs"],
        cached(&["crates/a/src/lib.rs"], vec![own]),
    );
    input.provenance = vec![Provenance {
        session: "ses_change".to_owned(),
        ..Provenance::default()
    }];
    let evaluation = evaluate(&policy, &input);
    assert!(missing(rule(&evaluation, "tests")).contains(&("test", "crates/b")));

    // An attestor set whose when is false accepts nothing.
    let off = loads(&BODY.replace(
        "identity_kinds = [\"ci\"]",
        "identity_kinds = [\"ci\"]\nwhen = 'false'",
    ));
    let evaluation = evaluate(
        &off,
        &scene(
            &["crates/a/src/lib.rs"],
            cached(&["crates/a/src/lib.rs"], passing_each()),
        ),
    );
    assert_eq!(missing(rule(&evaluation, "tests")).len(), 3);
}

#[test]
fn report_mode_counts_nothing() {
    let policy = policy_with("mode = \"report\"", "[transfer.uses]\n\"crates/*\" = []");
    let evaluation = evaluate(
        &policy,
        &scene(
            &["crates/a/src/lib.rs"],
            cached(&["crates/a/src/lib.rs"], passing_each()),
        ),
    );
    let tests = rule(&evaluation, "tests");
    assert_eq!(missing(tests).len(), 3);
    assert_eq!(transferred(tests), []);
    assert_eq!(selection(&evaluation).reused, 2);
    assert_eq!(selection(&evaluation).mode, "report");

    // The missed diagnostic still fires.
    let mut input = scene(
        &["crates/a/src/lib.rs"],
        cached(&["crates/a/src/lib.rs"], passing_each()),
    );
    input.evidence = vec![check("judged-b-fail", "crates/b", "fail", 2_000)];
    let evaluation = evaluate(&policy, &input);
    assert_eq!(
        diagnostic(&evaluation, "unaffected-crates", "uses").len(),
        1
    );
}

#[test]
fn when_and_input_problems() {
    let off = policy_with("when = 'false'", "[transfer.uses]\n\"crates/*\" = []");
    let evaluation = evaluate(
        &off,
        &scene(
            &["crates/a/src/lib.rs"],
            cached(&["crates/a/src/lib.rs"], passing_each()),
        ),
    );
    assert!(!selection(&evaluation).applies);
    assert_eq!(selection(&evaluation).why, "condition");
    assert_eq!(missing(rule(&evaluation, "tests")).len(), 3);

    let broken = policy_with(
        "when = 'change.files[5].size > 0'",
        "[transfer.uses]\n\"crates/*\" = []",
    );
    let evaluation = evaluate(
        &broken,
        &scene(
            &["crates/a/src/lib.rs"],
            cached(&["crates/a/src/lib.rs"], passing_each()),
        ),
    );
    assert!(!selection(&evaluation).applies);
    assert_eq!(selection(&evaluation).why, "error");
    assert_eq!(
        diagnostic(&evaluation, "unaffected-crates", "when").len(),
        1
    );

    let mut input = scene(
        &["crates/a/src/lib.rs"],
        cached(&["crates/a/src/lib.rs"], passing_each()),
    );
    input.provenance_ignored = 1;
    let evaluation = evaluate(&policy(), &input);
    assert!(!selection(&evaluation).applies);
    assert_eq!(selection(&evaluation).why, "input");
}

#[test]
fn sources_in_order() {
    // An earlier version's carry is recorded before a cached pass.
    let base = format!("{BODY}[transfer.uses]\n\"crates/*\" = []\n");
    let carrying = loads(&base.replace(
        "[[transfer]]\nname = \"unaffected-crates\"",
        "[[transfer]]\nname = \"earlier-tests\"\nfrom = \"earlier\"\nkinds = [\"test\"]\n\n[[transfer]]\nname = \"unaffected-crates\"",
    ));
    let mut input = scene(
        &["crates/a/src/lib.rs"],
        cached(&["crates/a/src/lib.rs"], passing_each()),
    );
    input.earlier = vec![reef_policy::input::Earlier {
        commit: "k0".to_owned(),
        tree: "c0".to_owned(),
        complete: true,
        evidence: vec![passing("tb-old", "crates/b")],
        ..reef_policy::input::Earlier::default()
    }];
    let evaluation = evaluate(&carrying, &input);
    let from_b: Vec<&str> = rule(&evaluation, "tests")
        .transferred
        .iter()
        .filter(|t| t.target == "crates/b")
        .map(|t| t.from.as_str())
        .collect();
    assert_eq!(from_b, ["earlier"]);

    // A submitted tree's transfer is recorded before a cached pass.
    let submitted = loads(&base.replace(
        "[[transfer]]\nname = \"unaffected-crates\"",
        "[[transfer]]\nname = \"submitted-tests\"\nfrom = \"submitted\"\nkinds = [\"test\"]\n\n[[transfer]]\nname = \"unaffected-crates\"",
    ));
    let mut input = scene(
        &["crates/a/src/lib.rs"],
        cached(&["crates/a/src/lib.rs"], passing_each()),
    );
    input.batch.tree = "t3".to_owned();
    input.batch.commit = "trial".to_owned();
    input.transfer = Transfer {
        tree: "c2".to_owned(),
        tested_tree: "t3".to_owned(),
        evidence: vec![passing("tb-submitted", "crates/b")],
        ..Transfer::default()
    };
    let evaluation = evaluate(&submitted, &input);
    let from_b: Vec<&str> = rule(&evaluation, "tests")
        .transferred
        .iter()
        .filter(|t| t.target == "crates/b")
        .map(|t| t.from.as_str())
        .collect();
    assert_eq!(from_b, ["submitted"]);

    // An object both an earlier version and a cached tree offer is read once.
    let mut input = scene(
        &["crates/a/src/lib.rs"],
        cached(&["crates/a/src/lib.rs"], vec![passing("tb", "crates/b")]),
    );
    input.earlier = vec![reef_policy::input::Earlier {
        commit: "k0".to_owned(),
        tree: "c0".to_owned(),
        complete: true,
        evidence: vec![passing("tb", "crates/b")],
        ..reef_policy::input::Earlier::default()
    }];
    let evaluation = evaluate(&carrying, &input);
    let tests = rule(&evaluation, "tests");
    assert_eq!(
        tests
            .transferred
            .iter()
            .filter(|t| t.target == "crates/b")
            .count(),
        1,
        "{tests:#?}"
    );
}

#[test]
fn budget() {
    let mut flood = Vec::new();
    for n in 0..=10_000 {
        flood.push(passing(&format!("t{n}"), ""));
    }
    let evaluation = evaluate(
        &policy(),
        &scene(
            &["crates/a/src/lib.rs"],
            cached(&["crates/a/src/lib.rs"], flood),
        ),
    );
    assert_eq!(missing(rule(&evaluation, "tests")).len(), 3);
    let warned = diagnostic(&evaluation, "transfer", "from");
    assert_eq!(warned.len(), 1, "{:#?}", evaluation.diagnostics);
    assert!(warned[0].contains("none is read"), "{}", warned[0]);
    assert!(
        evaluation
            .diagnostics
            .iter()
            .all(|d| !d.message.contains("on the tree count"))
    );
}

#[test]
fn listed_targets_and_whole_checks() {
    let body = BODY.replace(
        "from = \"unaffected\"\nkinds = [\"test\"]",
        "from = \"unaffected\"\nkinds = [\"test\"]\nignore = [\"**/*.md\"]",
    ) + "[transfer.uses]\n\"crates/*\" = []\n\n[[require]]\nname = \"clippy-a\"\nkinds = [\"test\"]\ntargets = [\"crates/a#clippy\"]\nattestors = [\"ci\"]\n";
    let policy = loads(&body);
    let evaluation = evaluate(
        &policy,
        &scene(
            &["docs/x.md"],
            cached(&["docs/x.md"], vec![passing_whole()]),
        ),
    );
    let clippy = rule(&evaluation, "clippy-a");
    assert!(missing(clippy).is_empty(), "{evaluation:#?}");
    assert_eq!(transferred(clippy), [("test", "", "unaffected", "parent")]);

    // Without every path ignored, the hand-listed target is not reused.
    let evaluation = evaluate(
        &policy,
        &scene(
            &["crates/b/src/lib.rs"],
            cached(&["crates/b/src/lib.rs"], vec![passing_whole()]),
        ),
    );
    assert_eq!(
        missing(rule(&evaluation, "clippy-a")),
        [("test", "crates/a#clippy")]
    );
}

#[test]
fn nested_and_root_targets() {
    let mut input = scene(
        &["crates/a/sub/x.rs"],
        cached(&["crates/a/sub/x.rs"], passing_each()),
    );
    input.targets = vec![targets(&["crates/a", "crates/a/sub", "."])];
    let evaluation = evaluate(&policy(), &input);
    assert_eq!(
        affected(selection(&evaluation)),
        [
            (".", "path", "crates/a/sub/x.rs"),
            ("crates/a", "path", "crates/a/sub/x.rs"),
            ("crates/a/sub", "path", "crates/a/sub/x.rs")
        ]
    );
    assert_eq!(selection(&evaluation).reused, 0);

    // ASCII case is ignored in the prefix match.
    let mut input = scene(
        &["crates/a/x.rs"],
        cached(&["crates/a/x.rs"], passing_each()),
    );
    input.targets = vec![TargetSet {
        kind: "test".to_owned(),
        patterns: vec!["crates/*/Cargo.toml".to_owned()],
        targets: vec!["Crates/A".to_owned()],
        cut: false,
    }];
    let evaluation = evaluate(&policy(), &input);
    assert_eq!(selection(&evaluation).affected_total, 1);
}

#[test]
fn load_errors_and_warnings() {
    let signoff = BODY.replace(
        "from = \"unaffected\"\nkinds = [\"test\"]",
        "from = \"unaffected\"\nkinds = [\"signoff\"]",
    );
    let found = errors(&signoff);
    assert_eq!(found[0].1, "kinds");
    assert!(found[0].2.contains("sign-off kind"), "{found:#?}");

    let behavior = BODY.replace(
        "from = \"unaffected\"\nkinds = [\"test\"]",
        "from = \"unaffected\"\nkinds = [\"behavioral-diff\"]",
    );
    let found = errors(&behavior);
    assert!(
        found[0].2.contains("base its requester chose"),
        "{found:#?}"
    );

    let earlier_uses = BODY.replace("from = \"unaffected\"", "from = \"earlier\"");
    let found = errors(&format!(
        "{earlier_uses}[transfer.uses]\n\"crates/*\" = []\n"
    ));
    assert!(
        found.iter().any(|(_, field, message)| field == "uses"
            && message.contains("only to from = \"unaffected\""))
    );

    let earlier_mode =
        BODY.replace("from = \"unaffected\"", "from = \"earlier\"") + "mode = \"report\"\n";
    let found = errors(&earlier_mode);
    assert!(found.iter().any(|(_, field, _)| field == "mode"));

    let sometimes = BODY.to_owned() + "mode = \"sometimes\"\n";
    let found = errors(&sometimes);
    assert!(
        found
            .iter()
            .any(|(_, field, message)| field == "mode" && message.contains("sometimes"))
    );

    let bad = BODY.to_owned() + "[transfer.uses]\n\"crates/[\" = []\n";
    let found = errors(&bad);
    assert!(found.iter().any(|(_, field, _)| field == "uses"));

    let mut many = BODY.to_owned() + "[transfer.uses]\n";
    for n in 0..1_001 {
        let _ = writeln!(many, "\"crates/k{n}\" = []");
    }
    let found = errors(&many);
    assert!(
        found
            .iter()
            .any(|(_, field, message)| field == "uses" && message.contains("1000"))
    );

    let other = BODY.replace("from = \"unaffected\"", "from = \"other\"");
    let found = errors(&other);
    assert!(found[0].2.contains("unaffected"), "{found:#?}");

    // Warnings: a kind no [[require]] names, and a whole kind with no
    // ignore.
    let unnamed = loads(&BODY.replace(
        "from = \"unaffected\"\nkinds = [\"test\"]",
        "from = \"unaffected\"\nkinds = [\"lint\"]",
    ));
    assert!(
        unnamed
            .warnings()
            .iter()
            .any(|warning| warning.message.contains("reuses nothing"))
    );
    assert!(
        unnamed
            .warnings()
            .iter()
            .any(|warning| warning.message.contains("checked whole"))
    );
    let with_ignore = loads(&BODY.replace(
        "from = \"unaffected\"\nkinds = [\"test\"]",
        "from = \"unaffected\"\nkinds = [\"lint\"]\nignore = [\"**/*.md\"]",
    ));
    assert!(
        !with_ignore
            .warnings()
            .iter()
            .any(|warning| warning.message.contains("checked whole"))
    );
}

#[test]
fn unchanged_beats_ignore() {
    let policy = policy_with(
        "ignore = [\"Cargo.lock\"]\nunchanged = [\"Cargo.lock\"]",
        "[transfer.uses]\n\"crates/*\" = []",
    );
    let evaluation = evaluate(
        &policy,
        &scene(&["Cargo.lock"], cached(&["Cargo.lock"], passing_each())),
    );
    let selection = selection(&evaluation);
    assert_eq!(selection.full, "unchanged");
    assert_eq!(selection.path, "Cargo.lock");
    assert_eq!(missing(rule(&evaluation, "tests")).len(), 3);
}

#[test]
fn a_cached_tree_is_never_the_judged_tree() {
    let policy = loads(&format!("{BODY}[transfer.uses]\n\"crates/*\" = []\n"));
    let mut input = scene(
        &["crates/a/src/lib.rs"],
        cached(&["crates/a/src/lib.rs"], passing_each()),
    );
    input.batch.tree = "t3".to_owned();
    input.batch.commit = "trial".to_owned();
    input.transfer = Transfer {
        tree: "c2".to_owned(),
        tested_tree: "t3".to_owned(),
        ..Transfer::default()
    };
    let mut same = cached(&["crates/a/src/lib.rs"], passing_each());
    same.tree = "t3".to_owned();
    same.commit = "trial".to_owned();
    input.cached.push(same);
    let evaluation = evaluate(&policy, &input);
    assert!(
        evaluation.cached.iter().all(|tree| tree.tree != "t3"),
        "{:#?}",
        evaluation.cached
    );
}
