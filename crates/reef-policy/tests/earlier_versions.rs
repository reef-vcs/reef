//! R3.48: `[[transfer]]` rules with `from = "earlier"` in the evaluator.

#![allow(missing_docs)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use reef_policy::input::{Change, Earlier, Evidence, File, Key, Resolution, Transfer};
use reef_policy::{Decision, EarlierRule, Evaluation, Input, Policy, RuleResult, Status};

const CI_ID: &str = "idn_00000000000000c1";
const ALICE_ID: &str = "idn_0000000000000001";
const BOB_ID: &str = "idn_00000000000000b0";
const CAROL_ID: &str = "idn_00000000000000c0";
const DAVE_ID: &str = "idn_00000000000000d0";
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
kinds = ["lint", "test"]
attestors = ["ci"]

[[signoff]]
name = "review"
paths = ["**"]
identities = ["bob", "dave"]

[[transfer]]
name = "reviewed"
from = "earlier"
kinds = ["signoff", "lint"]
unchanged = ["CODEOWNERS"]

[[transfer]]
name = "docs-only"
from = "earlier"
kinds = ["test"]
ignore = ["**/*.md"]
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

fn check(id: &str, kind: &str, result: &str, at: i64) -> Evidence {
    evidence(
        id,
        kind,
        result,
        at,
        key("ci-main", CI_ID, "ci", "executor"),
    )
}

fn passing(id: &str, kind: &str) -> Evidence {
    check(id, kind, "pass", 1_000)
}

fn person(name: &str) -> Key {
    let id = match name {
        "alice" => ALICE_ID,
        "bob" => BOB_ID,
        "carol" => CAROL_ID,
        _ => DAVE_ID,
    };
    key(name, id, "person", "human")
}

fn signoff(id: &str, name: &str) -> Evidence {
    evidence(id, "signoff", "pass", 900, person(name))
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

fn version(edited: &[&str], evidence: Vec<Evidence>) -> Earlier {
    Earlier {
        commit: "k1".to_owned(),
        tree: "c1".to_owned(),
        complete: true,
        edited: edited.iter().map(|&p| p.to_owned()).collect(),
        edited_total: i64::try_from(edited.len()).unwrap(),
        evidence,
        ..Earlier::default()
    }
}

fn gate(paths: &[&str], judged: Vec<Evidence>, version: Earlier) -> Input {
    Input {
        change: change(paths),
        evidence: judged,
        earlier: vec![version],
        ..Input::default()
    }
}

fn reviewed() -> Vec<Evidence> {
    vec![
        signoff("s1", "bob"),
        passing("l1", "lint"),
        passing("t1", "test"),
    ]
}

fn evaluate(input: &Input) -> Evaluation {
    policy(POLICY).evaluate(input)
}

fn rule<'a>(evaluation: &'a Evaluation, name: &str) -> &'a RuleResult {
    evaluation
        .rules
        .iter()
        .find(|rule| rule.name == name)
        .unwrap_or_else(|| panic!("no rule {name} in {evaluation:#?}"))
}

fn carried(result: &RuleResult) -> Vec<(&str, &str, &str, &str)> {
    result
        .transferred
        .iter()
        .map(|t| {
            (
                t.kind.as_str(),
                t.rule.as_str(),
                t.commit.as_str(),
                t.edit.as_str(),
            )
        })
        .collect()
}

fn missing(result: &RuleResult) -> Vec<&str> {
    result
        .missing
        .iter()
        .map(|need| need.kind.as_str())
        .collect()
}

fn verdicts(evaluation: &Evaluation) -> Vec<(&str, bool, &str, &str)> {
    evaluation.earlier[0]
        .rules
        .iter()
        .map(
            |EarlierRule {
                 rule,
                 applies,
                 why,
                 path,
             }| { (rule.as_str(), *applies, why.as_str(), path.as_str()) },
        )
        .collect()
}

#[test]
fn a_rebased_version_carries_its_signoff_and_lint() {
    let evaluation = evaluate(&gate(&["src/lib.rs"], Vec::new(), version(&[], reviewed())));
    assert_eq!(evaluation.decision, Decision::Allow, "{evaluation:#?}");
    let review = rule(&evaluation, "review");
    assert_eq!(review.status, Status::Satisfied);
    assert_eq!(carried(review), [("signoff", "reviewed", "k1", "rebased")]);
    assert_eq!(review.transferred[0].evidence_id, "s1");
    assert_eq!(review.transferred[0].tree, "c1");
    assert_eq!(review.transferred[0].target, "");
    assert_eq!(review.evidence_ids, ["s1"]);
    let checks = rule(&evaluation, "checks");
    assert_eq!(checks.status, Status::Satisfied);
    assert_eq!(
        carried(checks),
        [
            ("lint", "reviewed", "k1", "rebased"),
            ("test", "docs-only", "k1", "rebased")
        ]
    );
    assert_eq!(evaluation.earlier.len(), 1);
    assert_eq!(evaluation.earlier[0].commit, "k1");
    assert_eq!(evaluation.earlier[0].tree, "c1");
    assert_eq!(evaluation.earlier[0].edit, "rebased");
    assert_eq!(
        verdicts(&evaluation),
        [("reviewed", true, "", ""), ("docs-only", true, "", "")]
    );
}

#[test]
fn a_carried_version_is_named() {
    let mut carry = version(&[], reviewed());
    carry.carried = true;
    let evaluation = evaluate(&gate(&["src/lib.rs"], Vec::new(), carry));
    assert_eq!(evaluation.decision, Decision::Allow, "{evaluation:#?}");
    assert_eq!(evaluation.earlier[0].edit, "carried");
    for name in ["review", "checks"] {
        let result = rule(&evaluation, name);
        assert!(!result.transferred.is_empty(), "{result:#?}");
        assert!(
            result.transferred.iter().all(|t| t.edit == "carried"),
            "{result:#?}"
        );
    }
}

#[test]
fn an_amend_keeps_no_signoff() {
    let evaluation = evaluate(&gate(
        &["src/auth.rs"],
        Vec::new(),
        version(&["src/auth.rs"], reviewed()),
    ));
    assert_eq!(evaluation.decision, Decision::Block);
    let review = rule(&evaluation, "review");
    assert_eq!(review.status, Status::Unsatisfied);
    assert_eq!(review.signoff.as_ref().unwrap().have, 0);
    assert!(review.message.contains("(0 so far)"), "{}", review.message);
    assert_eq!(review.transferred, Vec::new());
    let checks = rule(&evaluation, "checks");
    assert_eq!(missing(checks), ["lint", "test"]);
    assert_eq!(checks.transferred, Vec::new());
    let earlier = &evaluation.earlier[0];
    assert_eq!(earlier.edit, "amended");
    assert_eq!(earlier.edited, ["src/auth.rs"]);
    assert_eq!(earlier.edited_total, 1);
    assert_eq!(
        verdicts(&evaluation),
        [
            ("reviewed", false, "edited", "src/auth.rs"),
            ("docs-only", false, "edited", "src/auth.rs")
        ]
    );
}

#[test]
fn an_ignored_amend_keeps_only_the_named_evidence() {
    for path in ["README.md", "Docs/X.MD"] {
        let evaluation = evaluate(&gate(
            &["src/lib.rs", path],
            Vec::new(),
            version(&[path], reviewed()),
        ));
        let checks = rule(&evaluation, "checks");
        assert_eq!(carried(checks), [("test", "docs-only", "k1", "amended")]);
        assert_eq!(missing(checks), ["lint"]);
        assert_eq!(rule(&evaluation, "review").status, Status::Unsatisfied);
        assert_eq!(
            verdicts(&evaluation),
            [
                ("reviewed", false, "edited", path),
                ("docs-only", true, "", "")
            ]
        );
    }
}

#[test]
fn a_moved_unchanged_path_stops_its_rule() {
    let mut moved = version(&[], reviewed());
    moved.moved = vec!["codeowners".to_owned()];
    moved.moved_total = 1;
    let evaluation = evaluate(&gate(&["src/lib.rs"], Vec::new(), moved));
    assert_eq!(
        verdicts(&evaluation),
        [
            ("reviewed", false, "moved", "codeowners"),
            ("docs-only", true, "", "")
        ]
    );
    assert_eq!(rule(&evaluation, "review").status, Status::Unsatisfied);
    let checks = rule(&evaluation, "checks");
    assert_eq!(carried(checks), [("test", "docs-only", "k1", "rebased")]);
    assert_eq!(missing(checks), ["lint"]);
}

#[test]
fn an_unread_or_cut_version_carries_nothing() {
    let nothing = |version: Earlier, edit: &str, why: &str| {
        let evaluation = evaluate(&gate(&["src/lib.rs"], Vec::new(), version));
        assert_eq!(evaluation.decision, Decision::Block);
        assert_eq!(evaluation.earlier[0].edit, edit);
        for verdict in verdicts(&evaluation) {
            assert_eq!((verdict.1, verdict.2), (false, why), "{evaluation:#?}");
        }
        for name in ["review", "checks"] {
            assert_eq!(rule(&evaluation, name).transferred, Vec::new());
        }
    };
    let mut unread = version(&[], reviewed());
    unread.complete = false;
    nothing(unread, "unread", "unread");
    let mut cut = version(&[], reviewed());
    cut.edited_total = 1;
    nothing(cut, "amended", "edited");
    let mut treeless = version(&[], reviewed());
    treeless.tree = String::new();
    nothing(treeless, "unread", "unread");
}

#[test]
fn the_judged_trees_verdict_wins_and_a_fail_never_carries() {
    let evaluation = evaluate(&gate(
        &["src/lib.rs"],
        vec![check("l2", "lint", "fail", 2_000)],
        version(&[], reviewed()),
    ));
    let checks = rule(&evaluation, "checks");
    assert_eq!(checks.failed.len(), 1, "{checks:#?}");
    assert_eq!(checks.failed[0].evidence_ids, ["l2"]);
    assert!(checks.transferred.iter().all(|t| t.kind != "lint"));

    let evaluation = evaluate(&gate(
        &["src/lib.rs"],
        Vec::new(),
        version(
            &[],
            vec![
                passing("l1", "lint"),
                check("l3", "lint", "fail", 3_000),
                passing("t1", "test"),
            ],
        ),
    ));
    let checks = rule(&evaluation, "checks");
    assert_eq!(missing(checks), ["lint"]);
    assert!(checks.failed.is_empty(), "{checks:#?}");
}

#[test]
fn built_in_signoff_rules_take_only_the_judged_tree() {
    let evaluation = evaluate(&gate(
        &["reef-policy.toml"],
        Vec::new(),
        version(&[], vec![signoff("a1", "alice"), signoff("s1", "bob")]),
    ));
    let owners = rule(&evaluation, "builtin:owners");
    assert_eq!(owners.status, Status::Unsatisfied, "{owners:#?}");
    assert_eq!(owners.transferred, Vec::new());
    let review = rule(&evaluation, "review");
    assert_eq!(review.status, Status::Satisfied);
    assert_eq!(carried(review), [("signoff", "reviewed", "k1", "rebased")]);

    let mut resolving = gate(
        &["src/lib.rs"],
        Vec::new(),
        version(&[], vec![signoff("a1", "alice")]),
    );
    resolving.change.resolutions = vec![Resolution {
        assignment: "asg_0000000000000001".to_owned(),
        tier: "approve".to_owned(),
        attempts: 1,
        limit: 3,
        approval: true,
        resolver_actor: "agent".to_owned(),
        conflicted_commit: "3333".to_owned(),
        escalated: false,
    }];
    let resolution = evaluate(&resolving);
    assert_eq!(
        rule(&resolution, "builtin:resolution").status,
        Status::Unsatisfied
    );

    let independent = policy(&format!(
        "{POLICY}\n[[independent_tests]]\nname = \"core-tests\"\ncode = [\"src/**\"]\ntests = [\"tests/**\"]\n"
    ));
    let evaluation = independent.evaluate(&gate(
        &["src/lib.rs", "tests/lib.rs"],
        Vec::new(),
        version(&[], vec![signoff("s1", "bob")]),
    ));
    let core = rule(&evaluation, "core-tests");
    assert_eq!(core.status, Status::Satisfied, "{core:#?}");
    assert_eq!(carried(core), [("signoff", "reviewed", "k1", "rebased")]);
}

#[test]
fn only_trusted_signers_carry() {
    let mut revoked = signoff("s2", "dave");
    revoked.key.status = "revoked".to_owned();
    let evaluation = evaluate(&gate(
        &["src/lib.rs"],
        Vec::new(),
        version(&[], vec![signoff("s1", "carol"), revoked]),
    ));
    let review = rule(&evaluation, "review");
    assert_eq!(review.status, Status::Unsatisfied, "{review:#?}");
    assert_eq!(review.transferred, Vec::new());

    let verified = policy(&POLICY.replace(
        "identities = [\"bob\", \"dave\"]",
        "identities = [\"bob\", \"dave\"]\npresence = \"user_verified\"",
    ));
    let mut touched = signoff("s1", "bob");
    touched.key.presence = "user_verified".to_owned();
    touched.key.passkey = "0".repeat(64);
    touched.key.passkey_origin = "http://reef.localhost:17333".to_owned();
    let evaluation = verified.evaluate(&gate(
        &["src/lib.rs"],
        Vec::new(),
        version(&[], vec![touched]),
    ));
    let review = rule(&evaluation, "review");
    assert_eq!(review.status, Status::Unsatisfied, "{review:#?}");
    assert_eq!(review.transferred, Vec::new());
}

#[test]
fn nothing_carries_without_a_rule_or_beside_a_transfer() {
    let without = policy(POLICY.split("[[transfer]]").next().unwrap());
    let evaluation = without.evaluate(&gate(&["src/lib.rs"], Vec::new(), version(&[], reviewed())));
    assert_eq!(evaluation.decision, Decision::Block);
    assert_eq!(evaluation.earlier, []);
    assert!(
        evaluation
            .rules
            .iter()
            .all(|rule| rule.transferred.is_empty())
    );

    let mut tested = gate(&["src/lib.rs"], Vec::new(), version(&[], reviewed()));
    tested.change.tree = "c2".to_owned();
    tested.batch.tree = "t3".to_owned();
    tested.transfer = Transfer {
        tree: "c2".to_owned(),
        tested_tree: "t3".to_owned(),
        ..Transfer::default()
    };
    let evaluation = evaluate(&tested);
    assert!(evaluation.earlier.is_empty(), "{evaluation:#?}");
    assert!(
        evaluation
            .rules
            .iter()
            .all(|rule| rule.transferred.is_empty())
    );

    for (commit, tree) in [("k1", "c2"), ("k2", "c1")] {
        let mut same = version(&[], reviewed());
        commit.clone_into(&mut same.commit);
        tree.clone_into(&mut same.tree);
        let evaluation = evaluate(&gate(&["src/lib.rs"], Vec::new(), same));
        assert!(evaluation.earlier.is_empty(), "{commit} {tree}");
        assert!(
            evaluation
                .rules
                .iter()
                .all(|rule| rule.transferred.is_empty())
        );
    }
}

#[test]
fn a_when_that_is_false_or_errors_carries_nothing() {
    let with_when = |when: &str| {
        policy(&POLICY.replace(
            "unchanged = [\"CODEOWNERS\"]",
            &format!("unchanged = [\"CODEOWNERS\"]\nwhen = '{when}'"),
        ))
    };
    let evaluation =
        with_when("false").evaluate(&gate(&["src/lib.rs"], Vec::new(), version(&[], reviewed())));
    assert_eq!(
        verdicts(&evaluation)[0],
        ("reviewed", false, "condition", "")
    );
    assert_eq!(rule(&evaluation, "review").status, Status::Unsatisfied);

    let mut input = gate(&["src/lib.rs"], Vec::new(), version(&[], reviewed()));
    let mut second = version(&[], Vec::new());
    "k0".clone_into(&mut second.commit);
    "c0".clone_into(&mut second.tree);
    input.earlier.push(second);
    let evaluation = with_when("change.files[5].size > 0").evaluate(&input);
    assert_eq!(evaluation.earlier.len(), 2);
    for version in &evaluation.earlier {
        assert_eq!(version.rules[0].why, "error", "{version:#?}");
    }
    let reported = evaluation
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.rule == "reviewed" && diagnostic.field == "when")
        .count();
    assert_eq!(reported, 1, "{:#?}", evaluation.diagnostics);
}

#[test]
fn one_signer_counts_once() {
    let evaluation = evaluate(&gate(
        &["src/lib.rs"],
        vec![signoff("s2", "bob")],
        version(&[], reviewed()),
    ));
    let review = rule(&evaluation, "review");
    assert_eq!(review.signoff.as_ref().unwrap().have, 1);
    assert_eq!(review.evidence_ids, ["s2"]);
    assert_eq!(review.transferred, Vec::new());

    let two = policy(&POLICY.replace(
        "identities = [\"bob\", \"dave\"]",
        "identities = [\"bob\", \"dave\"]\ncount = 2",
    ));
    let evaluation = two.evaluate(&gate(
        &["src/lib.rs"],
        vec![signoff("s3", "dave")],
        version(&[], vec![signoff("s1", "bob")]),
    ));
    let review = rule(&evaluation, "review");
    assert_eq!(review.status, Status::Satisfied, "{review:#?}");
    assert_eq!(review.signoff.as_ref().unwrap().have, 2);
    assert_eq!(review.evidence_ids, ["s1", "s3"]);
    assert_eq!(carried(review), [("signoff", "reviewed", "k1", "rebased")]);
    assert_eq!(review.transferred[0].evidence_id, "s1");
}

#[test]
fn earlier_objects_are_marked() {
    let marked = policy(&format!(
        "{POLICY}\n[[rule]]\nname = \"marked\"\nexpr = 'evidence.filter(e, e.transferred_from == \"c1\").size() == 2'\n"
    ));
    let evaluation = marked.evaluate(&gate(
        &["src/lib.rs"],
        vec![passing("j1", "test")],
        version(
            &[],
            vec![
                signoff("s1", "bob"),
                passing("l1", "lint"),
                passing("x1", "fmt"),
            ],
        ),
    ));
    assert_eq!(
        rule(&evaluation, "marked").status,
        Status::Satisfied,
        "{evaluation:#?}"
    );
    assert_eq!(evaluation.input.evidence, 1);
}

// Review round: an amended version's objects never join `evidence`, so CEL
// cannot read them and they cannot crowd out the judged tree's.
#[test]
fn a_version_no_rule_allows_offers_nothing() {
    let reviewing = policy(&format!(
        "{POLICY}\n[[rule]]\nname = \"cel-review\"\nexpr = 'evidence.exists(e, e.kind == \"signoff\" && e.result == \"pass\")'\n"
    ));
    let evaluation = reviewing.evaluate(&gate(
        &["src/auth.rs"],
        Vec::new(),
        version(&["src/auth.rs"], reviewed()),
    ));
    assert_eq!(rule(&evaluation, "cel-review").status, Status::Unsatisfied);

    let flood: Vec<Evidence> = (0..10_000)
        .map(|n| check(&format!("l{n}"), "lint", "pass", 1_000 + n))
        .collect();
    let judged = vec![
        passing("j1", "lint"),
        passing("j2", "test"),
        signoff("s9", "dave"),
    ];
    let evaluation = evaluate(&gate(
        &["src/lib.rs"],
        judged.clone(),
        version(&["src/lib.rs"], flood.clone()),
    ));
    assert_eq!(
        evaluation.decision,
        Decision::Allow,
        "{:#?}",
        evaluation.rules
    );

    let mut over = flood;
    over.push(check("l-last", "lint", "pass", 50_000));
    let evaluation = evaluate(&gate(&["src/lib.rs"], judged, version(&[], over)));
    assert_eq!(
        evaluation.decision,
        Decision::Allow,
        "{:#?}",
        evaluation.rules
    );
    assert_eq!(rule(&evaluation, "checks").transferred, []);
    assert!(
        evaluation
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("none is read")),
        "{:#?}",
        evaluation.diagnostics
    );
}

// Review round: a person's own verdict on the judged tree decides for them,
// and their newest verdict across the versions must pass to carry.
#[test]
fn a_persons_newer_fail_stops_their_carry() {
    let mut fail = signoff("s2", "bob");
    "fail".clone_into(&mut fail.result);
    fail.added_at = 5_000;
    let evaluation = evaluate(&gate(
        &["src/lib.rs"],
        vec![fail.clone()],
        version(&[], vec![signoff("s1", "bob")]),
    ));
    let review = rule(&evaluation, "review");
    assert_eq!(review.status, Status::Unsatisfied, "{review:#?}");
    assert_eq!(review.transferred, Vec::new());

    let mut input = gate(&["src/lib.rs"], Vec::new(), version(&[], vec![fail]));
    let mut older = version(&[], vec![signoff("s1", "bob")]);
    "k0".clone_into(&mut older.commit);
    "c0".clone_into(&mut older.tree);
    input.earlier.push(older);
    let review = rule(&evaluate(&input), "review").clone();
    assert_eq!(review.status, Status::Unsatisfied, "{review:#?}");
    assert_eq!(review.transferred, Vec::new());
}

// Review round: two versions on one tree are read once, as the newest.
// Review of #471: two versions may share a tree with different diffs, so
// each is read on its own, its objects count only through it, and the
// record names the one that offered them.
#[test]
fn versions_at_one_tree_keep_their_own_objects() {
    let at = |commit: &str, edited: &[&str], evidence: Vec<Evidence>| Earlier {
        commit: commit.to_owned(),
        ..version(edited, evidence)
    };
    let older_carried = |mut version: Earlier| {
        version.carried = true;
        version
    };
    let edits = |evaluation: &Evaluation| -> Vec<(String, String)> {
        evaluation
            .earlier
            .iter()
            .map(|v| (v.commit.clone(), v.edit.clone()))
            .collect()
    };

    // The newer version at the reviewed tree reverted a base edit; the
    // sign-off was given on the older one.
    let mut input = gate(&["src/lib.rs"], Vec::new(), at("k1b", &[], Vec::new()));
    input.earlier.push(at("k1a", &["b.txt"], reviewed()));
    let evaluation = evaluate(&input);
    assert_eq!(
        rule(&evaluation, "review").status,
        Status::Unsatisfied,
        "{evaluation:#?}"
    );
    assert_eq!(carried(rule(&evaluation, "review")), []);
    assert_eq!(carried(rule(&evaluation, "checks")), []);
    assert_eq!(
        edits(&evaluation),
        [
            ("k1b".to_owned(), "rebased".to_owned()),
            ("k1a".to_owned(), "amended".to_owned())
        ]
    );

    // Swapped: the older version is the unchanged one, and its objects
    // carry under its own name.
    let mut input = gate(
        &["src/lib.rs"],
        Vec::new(),
        at("k1b", &["b.txt"], Vec::new()),
    );
    input
        .earlier
        .push(older_carried(at("k1a", &[], reviewed())));
    let evaluation = evaluate(&input);
    assert_eq!(
        carried(rule(&evaluation, "review")),
        [("signoff", "reviewed", "k1a", "carried")]
    );

    // An object two versions offer belongs to the first that takes it.
    let mut input = gate(&["src/lib.rs"], Vec::new(), at("k1b", &[], reviewed()));
    input
        .earlier
        .push(older_carried(at("k1a", &[], reviewed())));
    let evaluation = evaluate(&input);
    assert_eq!(
        carried(rule(&evaluation, "review")),
        [("signoff", "reviewed", "k1b", "rebased")]
    );

    // One version per commit.
    let mut input = gate(&["src/lib.rs"], Vec::new(), version(&[], reviewed()));
    input.earlier.push(version(&["b.txt"], Vec::new()));
    let evaluation = evaluate(&input);
    assert_eq!(
        edits(&evaluation),
        [("k1".to_owned(), "rebased".to_owned())]
    );
}

// Review round: presence gates only a pass, so a person's fail without a
// touch still decides for them.
#[test]
fn a_fail_without_presence_still_decides() {
    let verified = policy(&format!(
        "{}\n[passkeys]\nbob = [{{ fingerprint = \"{}\", origin = \"http://reef.localhost:17333\" }}]\n",
        POLICY.replace(
            "identities = [\"bob\", \"dave\"]",
            "identities = [\"bob\", \"dave\"]\npresence = \"user_verified\"",
        ),
        "0".repeat(64)
    ));
    let mut touched = signoff("s1", "bob");
    touched.key.presence = "user_verified".to_owned();
    touched.key.passkey = "0".repeat(64);
    touched.key.passkey_origin = "http://0123456789abcdef.reef.localhost:17333".to_owned();
    let alone = verified.evaluate(&gate(
        &["src/lib.rs"],
        Vec::new(),
        version(&[], vec![touched.clone()]),
    ));
    assert_eq!(
        rule(&alone, "review").status,
        Status::Satisfied,
        "{alone:#?}"
    );

    let mut fail = signoff("s2", "bob");
    "fail".clone_into(&mut fail.result);
    fail.added_at = 5_000;
    let evaluation = verified.evaluate(&gate(
        &["src/lib.rs"],
        vec![fail],
        version(&[], vec![touched.clone()]),
    ));
    let review = rule(&evaluation, "review");
    assert_eq!(review.status, Status::Unsatisfied, "{review:#?}");
    assert_eq!(review.transferred, Vec::new());

    // Across versions too: a newer pass without the presence does not stop
    // the touched one, and a newer fail without it does.
    for (result, status) in [("pass", Status::Satisfied), ("fail", Status::Unsatisfied)] {
        let mut newer = signoff("s4", "bob");
        result.clone_into(&mut newer.result);
        newer.added_at = 5_000;
        let mut input = gate(&["src/lib.rs"], Vec::new(), version(&[], vec![newer]));
        let mut older = version(&[], vec![touched.clone()]);
        "k0".clone_into(&mut older.commit);
        "c0".clone_into(&mut older.tree);
        input.earlier.push(older);
        let evaluation = verified.evaluate(&input);
        assert_eq!(rule(&evaluation, "review").status, status, "{result}");
    }

    // A pass without the presence neither counts nor decides.
    let mut untouched = signoff("s3", "bob");
    untouched.added_at = 5_000;
    let evaluation = verified.evaluate(&gate(
        &["src/lib.rs"],
        vec![untouched],
        version(&[], vec![touched]),
    ));
    assert_eq!(
        rule(&evaluation, "review").status,
        Status::Satisfied,
        "{evaluation:#?}"
    );
}

// Re-review of #471 (fix round 2): a behavioral diff's base is whatever its
// requester asked for, so a diff of an earlier version's tree against the
// judged commit's parent would pass `on_base`. A `from = "earlier"` rule
// cannot name the kind.
#[test]
fn a_behavioral_diff_cannot_carry_from_an_earlier_version() {
    let body = r#"
version = 1

[owners]
identities = ["alice"]

[attestors.ci]
identities = ["ci-main"]
identity_kinds = ["ci"]

[[require]]
name = "behavior"
kinds = ["behavioral-diff"]
attestors = ["ci"]

[[transfer]]
name = "carry-behavior"
from = "earlier"
kinds = ["lint", "behavioral-diff"]
"#;
    let errors = Policy::load(body.as_bytes()).unwrap_err();
    assert_eq!(
        errors
            .iter()
            .map(|e| (e.rule.as_str(), e.field.as_str(), e.message.as_str()))
            .collect::<Vec<_>>(),
        [(
            "carry-behavior",
            "kinds",
            "\"behavioral-diff\" is measured against a base its requester chose, so it never carries from an earlier version"
        )]
    );
}
