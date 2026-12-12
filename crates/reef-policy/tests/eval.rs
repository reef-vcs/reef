//! R3.07's evaluator tests (the brief's tests 3 to 8): attestor sets,
//! required evidence, the declared tables, free rules, the cost bound over
//! a real input, and determinism.

#![allow(missing_docs)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::fmt::Write as _;

use reef_policy::input::{
    Artifact, Change, Evidence, File, Key, ProposedPolicy, Provenance, Resolution, Stack,
    StackChange,
};
use reef_policy::{Decision, Evaluation, Input, Policy, RuleResult, Status};

const ALICE_ID: &str = "idn_0000000000000001";
const CI_ID: &str = "idn_00000000000000c1";
const AUTHORITY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn key(identity: &str, id: &str, kind: &str, actor: &str) -> Key {
    Key {
        id: format!("key-{identity}-{actor}"),
        status: "bound".to_owned(),
        identity: identity.to_owned(),
        identity_id: id.to_owned(),
        identity_kind: kind.to_owned(),
        actor: actor.to_owned(),
        agent: String::new(),
        session: format!("ses_{identity}"),
        presence: "none".to_owned(),
        passkey: String::new(),
        passkey_origin: String::new(),
        custody: "client".to_owned(),
        authority: AUTHORITY.to_owned(),
        issuer_kind: "reef-daemon".to_owned(),
        oidc_issuer: String::new(),
        oidc_subject: String::new(),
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

fn change(paths: &[&str]) -> Change {
    Change {
        id: "c0ffee".to_owned(),
        commit: "1111".to_owned(),
        tree: "2222".to_owned(),
        paths: paths.iter().map(|&p| p.to_owned()).collect(),
        files: paths
            .iter()
            .map(|&p| File {
                path: p.to_owned(),
                status: "modified".to_owned(),
                lines_added: 10,
                lines_removed: 2,
                size: 100,
                ..File::default()
            })
            .collect(),
        lines_added: 10 * i64::try_from(paths.len()).unwrap(),
        lines_removed: 2 * i64::try_from(paths.len()).unwrap(),
        ..Change::default()
    }
}

fn input(paths: &[&str], evidence: Vec<Evidence>) -> Input {
    Input {
        change: change(paths),
        evidence,
        ..Input::default()
    }
}

const HEAD: &str = r#"
version = 1
[owners]
groups = ["maintainers"]
[groups]
maintainers = ["alice", "idn_0000000000000002"]
"#;

fn policy(body: &str) -> Policy {
    let text = format!("{HEAD}{body}");
    Policy::load(text.as_bytes()).unwrap_or_else(|errors| panic!("{text}\n{errors:#?}"))
}

fn rule<'a>(evaluation: &'a Evaluation, name: &str) -> &'a RuleResult {
    evaluation
        .rules
        .iter()
        .find(|rule| rule.name == name)
        .unwrap_or_else(|| panic!("no rule {name} in {evaluation:#?}"))
}

const REQUIRE_TEST_FROM: &str = r#"
[[require]]
name = "tests"
kinds = ["test"]
attestors = ["set"]
"#;

fn attests(set: &str, e: Evidence) -> bool {
    let policy = policy(&format!("[attestors.set]\n{set}\n{REQUIRE_TEST_FROM}"));
    let evaluation = policy.evaluate(&input(&["src/a.rs"], vec![e]));
    rule(&evaluation, "tests").status == Status::Satisfied
}

// Test 3.
#[test]
fn attestor_sets_select_by_identity_kind_actor_authority_and_presence() {
    let pass = |key: Key| evidence("e1", "test", "pass", 1_000, key);
    assert!(attests(r#"identities = ["ci-main"]"#, pass(ci())));
    assert!(attests(&format!(r#"identities = ["{CI_ID}"]"#), pass(ci())));
    assert!(!attests(
        r#"identities = ["idn_00000000000000ff"]"#,
        pass(ci())
    ));
    assert!(attests(
        r#"groups = ["maintainers"]"#,
        pass(key("alice", ALICE_ID, "person", "executor"))
    ));
    assert!(!attests(r#"groups = ["maintainers"]"#, pass(ci())));
    assert!(!attests(
        "identities = [\"ci-main\"]\nidentity_kinds = [\"person\"]",
        pass(ci())
    ));
    // The default actor is `executor`: an agent's or a human's key is not.
    assert!(!attests(
        r#"identities = ["ci-main"]"#,
        pass(key("ci-main", CI_ID, "ci", "agent"))
    ));
    assert!(attests(
        "identities = [\"ci-main\"]\nactors = [\"agent\"]",
        pass(key("ci-main", CI_ID, "ci", "agent"))
    ));
    assert!(attests(
        &format!("identities = [\"ci-main\"]\nauthorities = [\"{AUTHORITY}\"]"),
        pass(ci())
    ));
    assert!(!attests(
        &format!(
            "identities = [\"ci-main\"]\nauthorities = [\"{}\"]",
            "b".repeat(64)
        ),
        pass(ci())
    ));
    // A verified key whose passkey the policy does not pin has none.
    let mut verified = ci();
    verified.presence = "user_verified".to_owned();
    verified.passkey = "0".repeat(64);
    assert!(!attests(
        "identities = [\"ci-main\"]\npresence = \"user_verified\"",
        pass(verified)
    ));
    assert!(!attests(
        "identities = [\"ci-main\"]\npresence = \"user_verified\"",
        pass(ci())
    ));
    for status in ["unbound", "expired", "revoked", "invalid"] {
        let mut key = ci();
        key.status = status.to_owned();
        assert!(
            !attests(r#"identities = ["ci-main"]"#, pass(key)),
            "{status}"
        );
    }
}

// R3.42: `issuer_kinds` keeps a set to keyless keys (or to the daemon's),
// and a `when` can read the keyless key's OIDC issuer and subject.
#[test]
fn attestor_sets_select_by_issuer_kind() {
    let pass = |key: Key| evidence("e1", "test", "pass", 1_000, key);
    let keyless = || Key {
        issuer_kind: "sigstore".to_owned(),
        oidc_issuer: "https://token.actions.githubusercontent.com".to_owned(),
        oidc_subject: "https://github.com/o/r/.github/workflows/ci.yml@refs/heads/main".to_owned(),
        ..ci()
    };
    let keyless_only = "identities = [\"ci-main\"]\nissuer_kinds = [\"sigstore\"]";
    assert!(attests(keyless_only, pass(keyless())));
    assert!(!attests(keyless_only, pass(ci())));
    assert!(attests(r#"identities = ["ci-main"]"#, pass(keyless())));
    assert!(attests(
        "identities = [\"ci-main\"]\nissuer_kinds = [\"reef-daemon\"]",
        pass(ci())
    ));
    assert!(attests(
        "identities = [\"ci-main\"]\nwhen = 'e.key.oidc_subject.endsWith(\"@refs/heads/main\")'",
        pass(keyless())
    ));
    assert!(!attests(
        "identities = [\"ci-main\"]\nwhen = 'e.key.oidc_subject.endsWith(\"@refs/heads/main\")'",
        pass(ci())
    ));
    // An unknown issuer kind is refused at load.
    let text = format!(
        "{HEAD}[attestors.set]\nidentities = [\"ci-main\"]\nissuer_kinds = [\"fulcio\"]\n{REQUIRE_TEST_FROM}"
    );
    assert!(Policy::load(text.as_bytes()).is_err());
}

#[test]
fn evidence_from_the_change_itself_is_excluded_by_default() {
    let mut by_session = evidence("e1", "test", "pass", 1_000, ci());
    by_session.key.session = "ses_workspace".to_owned();
    let mut by_agent = evidence("e2", "test", "pass", 1_000, ci());
    by_agent.key.agent = "claude@mac".to_owned();
    let mut added_by = evidence("e3", "test", "pass", 1_000, ci());
    added_by.added_by_agent = "claude@mac".to_owned();
    let record = Provenance {
        id: "prv_1".to_owned(),
        session: "ses_workspace".to_owned(),
        agent: "claude@mac".to_owned(),
        signature: "valid".to_owned(),
        key: Key {
            identity_id: CI_ID.to_owned(),
            ..ci()
        },
        ..Provenance::default()
    };
    for e in [by_session, by_agent, added_by] {
        for (self_, expected) in [("", false), ("self = \"allow\"", true)] {
            let policy = policy(&format!(
                "[attestors.set]\nidentities = [\"ci-main\"]\n{self_}\n{REQUIRE_TEST_FROM}"
            ));
            let mut input = input(&["a"], vec![e.clone()]);
            input.provenance = vec![record.clone()];
            let evaluation = policy.evaluate(&input);
            assert_eq!(
                rule(&evaluation, "tests").status == Status::Satisfied,
                expected,
                "{} with {self_:?}",
                e.id
            );
        }
    }
}

#[test]
fn an_attestor_when_reads_freshness_artifacts_and_annotations() {
    let mut fresh = evidence("e1", "test", "pass", 1_000, ci());
    fresh.fresh = true;
    fresh.artifacts = vec![Artifact {
        name: "test.log".to_owned(),
        state: "stored".to_owned(),
        ..Artifact::default()
    }];
    fresh.annotations.insert(
        "sandbox".to_owned(),
        serde_json::json!({"kind": "bubblewrap"}),
    );
    let stale = evidence("e2", "test", "pass", 1_000, ci());
    for (when, e, expected) in [
        ("e.fresh", fresh.clone(), true),
        ("e.fresh", stale.clone(), false),
        (
            "e.artifacts.exists(a, a.name == 'test.log' && a.state == 'stored')",
            fresh.clone(),
            true,
        ),
        (
            "e.annotations.sandbox.kind == 'bubblewrap'",
            fresh.clone(),
            true,
        ),
    ] {
        assert_eq!(
            attests(&format!("identities = [\"ci-main\"]\nwhen = \"{when}\""), e),
            expected,
            "{when}"
        );
    }
    // A `when` that errors leaves the object out, is reported, and blocks
    // through builtin:input.
    let policy = policy(&format!(
        "[attestors.set]\nidentities = [\"ci-main\"]\nwhen = \"e.annotations.sandbox.kind == 'x'\"\n{REQUIRE_TEST_FROM}"
    ));
    let evaluation = policy.evaluate(&input(&["a"], vec![stale]));
    assert_eq!(rule(&evaluation, "tests").status, Status::Unsatisfied);
    assert_eq!(
        evaluation.diagnostics.len(),
        1,
        "{:#?}",
        evaluation.diagnostics
    );
    assert_eq!(evaluation.diagnostics[0].rule, "attestors.set");
    assert_eq!(rule(&evaluation, "builtin:input").status, Status::Error);
}

#[test]
fn an_undecided_when_cannot_let_an_older_pass_decide() {
    // Review finding 2: five older passes, then a newer failure whose
    // condition errors. Leaving the failure out would allow.
    let policy = policy(&format!(
        "[attestors.set]\nidentities = [\"ci-main\"]\nwhen = \"e.annotations.sandbox.kind != ''\"\n{REQUIRE_TEST_FROM}"
    ));
    let mut evidence: Vec<Evidence> = (0..5)
        .map(|i| {
            let mut e = evidence(&format!("p{i}"), "test", "pass", 1_000 + i, ci());
            e.annotations.insert(
                "sandbox".to_owned(),
                serde_json::json!({"kind": "seatbelt"}),
            );
            e
        })
        .collect();
    evidence.push(self::evidence("fail", "test", "fail", 2_000, ci()));
    let evaluation = policy.evaluate(&input(&["a"], evidence));
    assert_eq!(evaluation.decision, Decision::Block);
    assert_eq!(rule(&evaluation, "builtin:input").status, Status::Error);
}

#[test]
fn a_failure_at_the_same_millisecond_wins() {
    let policy = policy(&format!(
        "[attestors.set]\nidentities = [\"ci-main\"]\n{REQUIRE_TEST_FROM}"
    ));
    let evaluation = policy.evaluate(&input(
        &["a"],
        vec![
            evidence("zzz-pass", "test", "pass", 1_000, ci()),
            evidence("aaa-fail", "test", "fail", 1_000, ci()),
        ],
    ));
    assert_eq!(
        rule(&evaluation, "tests").failed[0].evidence_ids,
        ["aaa-fail"]
    );
}

#[test]
fn unread_provenance_blocks() {
    let policy = policy("");
    let mut truncated = input(&["a"], Vec::new());
    truncated.provenance_ignored = 1;
    let evaluation = policy.evaluate(&truncated);
    assert_eq!(rule(&evaluation, "builtin:input").status, Status::Error);
}

#[test]
fn matches_runs_with_its_patterns_compiled_once() {
    let policy = policy(
        "[[rule]]\nname = \"ascii\"\nexpr = 'change.paths.all(p, p.matches(\"^[a-z/.]+$\")) && matches(change.id, \"^c\")'\n",
    );
    let paths: Vec<String> = (0..2_000)
        .map(|i| format!("src/f{i}.rs").replace(char::is_numeric, "x"))
        .collect();
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let evaluation = policy.evaluate(&input(&refs, Vec::new()));
    assert_eq!(
        rule(&evaluation, "ascii").status,
        Status::Satisfied,
        "{evaluation:#?}"
    );
    let bad = policy.evaluate(&input(&["src/Ü.rs"], Vec::new()));
    assert_eq!(rule(&bad, "ascii").status, Status::Unsatisfied);
    // A computed pattern too large to compile is the rule's error.
    let huge =
        self::policy("[[rule]]\nname = \"huge\"\nexpr = 'change.id.matches(change.description)'\n");
    let mut with = input(&["a"], Vec::new());
    with.change.description = "\\w{1000}\\w{1000}\\w{1000}".to_owned();
    assert_eq!(rule(&huge.evaluate(&with), "huge").status, Status::Error);
}

// Test 4.
#[test]
fn requirements_report_missing_and_failed_pairs() {
    let policy = policy(
        r#"
[attestors.ci]
identities = ["ci-main"]
[[require]]
name = "checks"
paths = ["crates/**"]
except = ["crates/**/*.md"]
kinds = ["test", "lint"]
targets = []
attestors = ["ci"]
"#,
    );
    let none = policy.evaluate(&input(&["crates/a.rs"], Vec::new()));
    let checks = rule(&none, "checks");
    assert_eq!(checks.status, Status::Unsatisfied);
    assert_eq!(checks.missing.len(), 2);
    assert_eq!(checks.missing[0].kind, "test");
    assert_eq!(checks.missing[0].target, "");
    assert_eq!(checks.missing[0].attestors, ["ci"]);
    assert_eq!(none.decision, Decision::Block);

    // Pass then fail is failed; fail then pass is satisfied: by witness time.
    let pass_then_fail = vec![
        evidence("p", "test", "pass", 1_000, ci()),
        evidence("f", "test", "fail", 2_000, ci()),
        evidence("l", "lint", "pass", 1_000, ci()),
    ];
    let evaluation = policy.evaluate(&input(&["crates/a.rs"], pass_then_fail));
    let checks = rule(&evaluation, "checks");
    assert_eq!(checks.failed.len(), 1);
    assert_eq!(checks.failed[0].evidence_ids, ["f"]);
    let mut fail_then_pass = vec![
        evidence("f", "test", "fail", 1_000, ci()),
        evidence("p", "test", "pass", 2_000, ci()),
        evidence("l", "lint", "pass", 1_000, ci()),
        // `error` is no verdict, and never counts.
        evidence("x", "test", "error", 3_000, ci()),
    ];
    // Claimed times do not matter.
    fail_then_pass[0].finished_at = 9_999;
    let evaluation = policy.evaluate(&input(&["crates/a.rs"], fail_then_pass));
    let checks = rule(&evaluation, "checks");
    assert_eq!(checks.status, Status::Satisfied, "{checks:#?}");
    assert_eq!(checks.evidence_ids, ["p", "l"]);
    assert_eq!(evaluation.decision, Decision::Allow);

    // An untrusted pass does not count.
    let alice = key("alice", ALICE_ID, "person", "executor");
    let evaluation = policy.evaluate(&input(
        &["crates/a.rs"],
        vec![
            evidence("t", "test", "pass", 1_000, alice.clone()),
            evidence("l", "lint", "pass", 1_000, alice),
        ],
    ));
    assert_eq!(rule(&evaluation, "checks").missing.len(), 2);

    // Paths and except decide whether it applies.
    let docs = policy.evaluate(&input(&["crates/a/README.md", "web/x.ts"], Vec::new()));
    assert_eq!(rule(&docs, "checks").status, Status::NotApplicable);
    assert_eq!(docs.decision, Decision::Allow);
}

#[test]
fn targets_need_one_object_each_and_do_not_make_a_whole_check() {
    let policy = policy(
        r#"
[attestors.ci]
identities = ["ci-main"]
[[require]]
name = "per-target"
kinds = ["test"]
targets = ["unit", "e2e"]
attestors = ["ci"]
[[require]]
name = "whole"
kinds = ["test"]
attestors = ["ci"]
when = "change.lines_added > 0"
"#,
    );
    let mut unit = evidence("u", "test", "pass", 1_000, ci());
    unit.target = "unit".to_owned();
    let evaluation = policy.evaluate(&input(&["a"], vec![unit]));
    let per_target = rule(&evaluation, "per-target");
    assert_eq!(per_target.missing.len(), 1);
    assert_eq!(per_target.missing[0].target, "e2e");
    assert_eq!(rule(&evaluation, "whole").missing.len(), 1);
    let mut empty = input(&["a"], Vec::new());
    empty.change.lines_added = 0;
    assert_eq!(
        rule(&policy.evaluate(&empty), "whole").status,
        Status::NotApplicable
    );
}

// Test 5.
#[test]
fn limits_count_after_except() {
    let policy = policy(
        r#"
[limits]
max_files = 2
max_lines = 30
max_file_size = "1KiB"
except = ["Cargo.lock"]
"#,
    );
    let ok = policy.evaluate(&input(&["a", "b", "Cargo.lock"], Vec::new()));
    assert_eq!(rule(&ok, "limits").status, Status::Satisfied);
    let mut big = input(&["a", "b", "c"], Vec::new());
    big.change.files[0].size = 4096;
    big.change.files[1].binary = true;
    big.change.files[1].lines_added = 0;
    big.change.files[1].lines_removed = 0;
    let evaluation = policy.evaluate(&big);
    let limits = rule(&evaluation, "limits");
    assert_eq!(limits.status, Status::Unsatisfied);
    assert!(
        limits.message.contains("3 files, over max_files 2"),
        "{}",
        limits.message
    );
    assert!(!limits.message.contains("lines"), "{}", limits.message);
    assert!(
        limits.message.contains("1 file over max_file_size 1024"),
        "{}",
        limits.message
    );
    assert_eq!(limits.paths, ["a"]);
}

#[test]
fn forbidden_paths_are_listed_up_to_twenty() {
    let policy = policy(
        r#"
[[forbid]]
name = "secrets"
paths = ["**/*.pem", "secrets/**"]
except = ["secrets/README.md"]
"#,
    );
    let paths: Vec<String> = (0..25).map(|i| format!("Secrets/k{i:02}.pem")).collect();
    let mut all: Vec<&str> = paths.iter().map(String::as_str).collect();
    all.push("secrets/README.md");
    let evaluation = policy.evaluate(&input(&all, Vec::new()));
    let secrets = rule(&evaluation, "secrets");
    assert_eq!(secrets.status, Status::Unsatisfied);
    assert_eq!(secrets.paths.len(), 20);
    assert_eq!(secrets.paths_total, 25);
    assert_eq!(
        rule(
            &policy.evaluate(&input(&["secrets/README.md"], Vec::new())),
            "secrets"
        )
        .status,
        Status::Satisfied
    );
    // A rename out of a forbidden path touches it too.
    let mut rename = input(&["keys/a.pem", "public/a.txt"], Vec::new());
    rename.change.files = vec![File {
        path: "public/a.txt".to_owned(),
        old_path: "keys/a.pem".to_owned(),
        status: "renamed".to_owned(),
        ..File::default()
    }];
    assert_eq!(
        rule(&policy.evaluate(&rename), "secrets").status,
        Status::Unsatisfied
    );
}

fn signoff(id: &str, identity: &str, identity_id: &str, at: i64) -> Evidence {
    evidence(
        id,
        "signoff",
        "pass",
        at,
        key(identity, identity_id, "person", "human"),
    )
}

#[test]
fn signoffs_count_distinct_people_with_actor_human() {
    let policy = policy(
        r#"
[[signoff]]
name = "ci-config"
paths = [".github/**"]
groups = ["maintainers"]
count = 2
"#,
    );
    let touched = &[".github/workflows/ci.yml"];
    let one = policy.evaluate(&input(
        touched,
        vec![
            signoff("s1", "alice", ALICE_ID, 1),
            signoff("s2", "alice", ALICE_ID, 2),
        ],
    ));
    let area = rule(&one, "ci-config");
    assert_eq!(area.status, Status::Unsatisfied);
    let need = area.signoff.as_ref().unwrap();
    assert_eq!((need.count, need.have), (2, 1));
    assert_eq!(need.signed_by, ["alice"]);
    assert!(
        area.message.contains("needs 2 sign-offs from maintainers"),
        "{}",
        area.message
    );
    let two = policy.evaluate(&input(
        touched,
        vec![
            signoff("s1", "alice", ALICE_ID, 1),
            signoff("s2", "bob", "idn_0000000000000002", 2),
        ],
    ));
    assert_eq!(rule(&two, "ci-config").status, Status::Satisfied);
    // An agent's key, a ci identity, a failing result and another kind do
    // not count.
    let mut agent = signoff("s3", "bob", "idn_0000000000000002", 2);
    agent.key.actor = "agent".to_owned();
    let mut ci_identity = signoff("s4", "bob", "idn_0000000000000002", 2);
    ci_identity.key.identity_kind = "ci".to_owned();
    let mut failing = signoff("s5", "bob", "idn_0000000000000002", 2);
    failing.result = "fail".to_owned();
    let mut other = signoff("s6", "bob", "idn_0000000000000002", 2);
    other.kind = "review".to_owned();
    for e in [agent, ci_identity, failing, other] {
        let evaluation = policy.evaluate(&input(
            touched,
            vec![signoff("s1", "alice", ALICE_ID, 1), e.clone()],
        ));
        assert_eq!(
            rule(&evaluation, "ci-config").status,
            Status::Unsatisfied,
            "{}",
            e.id
        );
    }
    assert_eq!(
        rule(
            &policy.evaluate(&input(&["src/a.rs"], Vec::new())),
            "ci-config"
        )
        .status,
        Status::NotApplicable
    );
}

#[test]
fn changes_to_the_policy_files_need_the_owners() {
    let policy = policy("");
    for file in ["reef-policy.toml", "reef-checks.toml", "REEF-POLICY.toml"] {
        let mut changed = input(&[file], Vec::new());
        changed.proposed_policy = ProposedPolicy {
            present: true,
            ..ProposedPolicy::default()
        };
        let evaluation = policy.evaluate(&changed);
        let owners = rule(&evaluation, "builtin:owners");
        assert_eq!(owners.status, Status::Unsatisfied, "{file}");
        assert!(
            owners
                .message
                .contains("reef-policy.toml or reef-checks.toml"),
            "{}",
            owners.message
        );
        changed.evidence = vec![signoff("s1", "alice", ALICE_ID, 1)];
        assert_eq!(
            rule(&policy.evaluate(&changed), "builtin:owners").status,
            Status::Satisfied,
            "{file}"
        );
    }
    let other = policy.evaluate(&input(&["docs/reef-policy.toml"], Vec::new()));
    assert_eq!(rule(&other, "builtin:owners").status, Status::NotApplicable);
}

const PASSKEY: &str = "3c9e0d5f6a7b8c9d0e1f2a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f";
/// What a pin names, and where a touch of it runs.
const SITE: &str = "http://reef.localhost:17333";
const ORIGIN: &str = "http://0123456789abcdef.reef.localhost:17333";
const BOB_ID: &str = "idn_0000000000000002";

/// `PASSKEY` pinned for `who` at `origin`, as a `[passkeys]` line.
fn pin(who: &str, origin: &str) -> String {
    format!("{who} = [{{ fingerprint = \"{PASSKEY}\", origin = \"{origin}\" }}]")
}

/// A policy whose attestor set, `[[signoff]]` and `[owners]` all ask for
/// `user_verified`, with `pins` as its `[passkeys]` lines.
fn verified_policy(pins: &str) -> Policy {
    let text = format!(
        r#"
version = 1
[groups]
maintainers = ["alice", "{BOB_ID}"]
[owners]
groups = ["maintainers"]
presence = "user_verified"
[passkeys]
{pins}
[attestors.people]
groups = ["maintainers"]
actors = ["human"]
presence = "user_verified"
[[require]]
name = "reviewed"
kinds = ["review"]
attestors = ["people"]
[[signoff]]
name = "area"
groups = ["maintainers"]
presence = "user_verified"
"#
    );
    Policy::load(text.as_bytes()).unwrap_or_else(|errors| panic!("{text}\n{errors:#?}"))
}

/// The three rules' statuses when `who` reviews and signs off a change to
/// the policy file with a key of `presence` and `passkey`, touched at
/// `origin`.
fn presence_statuses(
    policy: &Policy,
    who: (&str, &str),
    presence: &str,
    passkey: &str,
    origin: &str,
) -> [Status; 3] {
    let mut changed = input(&["reef-policy.toml"], Vec::new());
    changed.proposed_policy = ProposedPolicy {
        present: true,
        ..ProposedPolicy::default()
    };
    let signer = Key {
        presence: presence.to_owned(),
        passkey: passkey.to_owned(),
        passkey_origin: origin.to_owned(),
        ..key(who.0, who.1, "person", "human")
    };
    for (id, kind) in [("r1", "review"), ("s1", "signoff")] {
        changed
            .evidence
            .push(evidence(id, kind, "pass", 1, signer.clone()));
    }
    let evaluation = policy.evaluate(&changed);
    ["reviewed", "area", "builtin:owners"].map(|name| rule(&evaluation, name).status)
}

// R3.43's test 4: a `user_verified` key meets `presence = "user_verified"`
// only when the policy pins its passkey for its identity, by name or id.
#[test]
fn verified_presence_counts_only_with_a_pinned_passkey() {
    use Status::{Satisfied, Unsatisfied};
    let alice = ("alice", ALICE_ID);
    let bob = ("bob", BOB_ID);
    let by_name = verified_policy(&pin("alice", SITE));
    assert_eq!(by_name.warnings(), []);
    assert_eq!(
        presence_statuses(&by_name, alice, "user_verified", PASSKEY, ORIGIN),
        [Satisfied; 3]
    );
    // Pinned by id, for an identity a group lists by name, and the reverse.
    let by_id = verified_policy(&pin(ALICE_ID, SITE));
    assert_eq!(
        presence_statuses(&by_id, alice, "user_verified", PASSKEY, ORIGIN),
        [Satisfied; 3]
    );
    let bob_by_name = verified_policy(&pin("bob", SITE));
    assert_eq!(
        presence_statuses(&bob_by_name, bob, "user_verified", PASSKEY, ORIGIN),
        [Satisfied; 3]
    );
    // A pin for bob does not count for alice, even for the same passkey.
    assert_eq!(
        presence_statuses(&bob_by_name, alice, "user_verified", PASSKEY, ORIGIN),
        [Unsatisfied; 3]
    );
    // A passkey alice has not pinned, a key with no passkey, and a pinned
    // passkey on a certificate without verified presence.
    let other = "0".repeat(64);
    for (presence, passkey) in [
        ("user_verified", other.as_str()),
        ("user_verified", ""),
        ("none", PASSKEY),
    ] {
        assert_eq!(
            presence_statuses(&by_name, alice, presence, passkey, ORIGIN),
            [Unsatisfied; 3],
            "{presence} {passkey}"
        );
    }
    // The unpinned review is reported as rejected for its presence.
    let mut unpinned = input(&["src/a.rs"], vec![signoff("r1", "alice", ALICE_ID, 1)]);
    unpinned.evidence[0].kind = "review".to_owned();
    unpinned.evidence[0].key.presence = "user_verified".to_owned();
    unpinned.evidence[0].key.passkey = other;
    let evaluation = by_name.evaluate(&unpinned);
    let reviewed = rule(&evaluation, "reviewed");
    assert_eq!(reviewed.missing[0].rejected[0].why, "presence");
    // A requirement with no pin that could meet it is a warning, reported
    // by every evaluation.
    let unpinned_policy = verified_policy("");
    assert_eq!(unpinned_policy.warnings().len(), 3);
    assert!(
        unpinned_policy.warnings()[0]
            .message
            .starts_with("no passkey pinned for alice, idn_0000000000000002: no key of theirs will meet presence user_verified"),
        "{:#?}",
        unpinned_policy.warnings()
    );
    assert_eq!(
        unpinned_policy.evaluate(&unpinned).diagnostics,
        unpinned_policy.warnings()
    );
}

// #346: a pinned passkey's touch counts only at a pinned origin, in every
// reader of presence.
#[test]
fn verified_presence_counts_only_at_a_pinned_origin() {
    use Status::{Satisfied, Unsatisfied};
    let alice = ("alice", ALICE_ID);
    let policy = verified_policy(&pin("alice", SITE));
    for origin in [
        "http://0123456789abcdef.reef.localhost:17334",
        "http://reef.localhost:17333",
        "http://localhost:17333",
        "https://0123456789abcdef.reef.localhost:17333",
        "http://0123456789abcdef.reef.localhost:17333/",
        "",
    ] {
        assert_eq!(
            presence_statuses(&policy, alice, "user_verified", PASSKEY, origin),
            [Unsatisfied; 3],
            "{origin:?}"
        );
    }
    // One passkey pinned at two origins, by name and by id.
    let https = "https://reef.example:8443";
    let both = verified_policy(&format!("{}\n{}", pin("alice", SITE), pin(ALICE_ID, https)));
    for origin in [ORIGIN, https] {
        assert_eq!(
            presence_statuses(&both, alice, "user_verified", PASSKEY, origin),
            [Satisfied; 3],
            "{origin}"
        );
    }
    // A pin takes its fingerprint and its origin together: another
    // passkey's origin does not lend itself to this one.
    let other = "0".repeat(64);
    let crossed = verified_policy(&format!(
        "alice = [{{ fingerprint = \"{PASSKEY}\", origin = \"{SITE}\" }}, {{ fingerprint = \"{other}\", origin = \"{https}\" }}]"
    ));
    assert_eq!(
        presence_statuses(&crossed, alice, "user_verified", PASSKEY, https),
        [Unsatisfied; 3]
    );

    // What the evaluation says of each signer.
    let signer = |id: &str, passkey: &str, origin: &str| {
        let mut e = signoff(id, "alice", ALICE_ID, 1);
        e.key.presence = "user_verified".to_owned();
        e.key.passkey = passkey.to_owned();
        e.key.passkey_origin = origin.to_owned();
        e
    };
    let evaluation = policy.evaluate(&input(
        &["a"],
        vec![
            signer("s1", PASSKEY, ORIGIN),
            signer(
                "s2",
                PASSKEY,
                "http://0123456789abcdef.reef.localhost:49953",
            ),
            signer("s3", &other, ORIGIN),
        ],
    ));
    let said: Vec<_> = evaluation
        .verified
        .iter()
        .map(|v| (v.origin.as_str(), v.pinned, v.unpinned.as_str()))
        .collect();
    assert_eq!(
        said,
        [
            (ORIGIN, true, ""),
            (
                "http://0123456789abcdef.reef.localhost:49953",
                false,
                "origin"
            ),
            (ORIGIN, false, "passkey"),
        ]
    );
}

// R3.43, #346: CEL reads a key's passkey and the origin of its touch.
#[test]
fn cel_reads_a_keys_passkey() {
    let policy = policy(&format!(
        "[[rule]]\nname = \"pinned\"\nexpr = 'evidence.exists(e, e.key.passkey == \"{PASSKEY}\" && e.key.passkey_origin == \"{ORIGIN}\")'\n"
    ));
    let mut e = signoff("s1", "alice", ALICE_ID, 1);
    assert_eq!(
        rule(&policy.evaluate(&input(&["a"], vec![e.clone()])), "pinned").status,
        Status::Unsatisfied
    );
    e.key.passkey = PASSKEY.to_owned();
    e.key.passkey_origin = ORIGIN.to_owned();
    assert_eq!(
        rule(&policy.evaluate(&input(&["a"], vec![e])), "pinned").status,
        Status::Satisfied
    );
}

// R3.43: CEL reads a key's effective presence, so a rule of its own cannot
// count an unpinned passkey as a verified person.
#[test]
fn cel_reads_effective_presence() {
    let rule_text = "[[rule]]\nname = \"verified\"\nexpr = 'evidence.exists(e, e.key.presence == \"user_verified\")'\n";
    let unpinned = policy(rule_text);
    let pinned = policy(&format!("{rule_text}[passkeys]\n{}\n", pin("alice", SITE)));
    let mut e = signoff("s1", "alice", ALICE_ID, 1);
    e.key.presence = "user_verified".to_owned();
    e.key.passkey = PASSKEY.to_owned();
    e.key.passkey_origin = ORIGIN.to_owned();
    let changed = input(&["a"], vec![e]);
    assert_eq!(
        rule(&unpinned.evaluate(&changed), "verified").status,
        Status::Unsatisfied
    );
    assert_eq!(
        rule(&pinned.evaluate(&changed), "verified").status,
        Status::Satisfied
    );
    // Effective presence is a fixed point: a key already normalized reads
    // the same.
    for policy in [&unpinned, &pinned] {
        let key = &changed.evidence[0].key;
        let once = policy.presence(key).unwrap();
        let normalized = Key {
            presence: once.as_str().to_owned(),
            ..key.clone()
        };
        assert_eq!(policy.presence(&normalized), Some(once));
    }
}

fn resolved(tier: &str, approval: bool) -> Resolution {
    Resolution {
        assignment: "asg_0000000000000001".to_owned(),
        tier: tier.to_owned(),
        attempts: 1,
        limit: 3,
        approval,
        resolver_actor: "agent".to_owned(),
        conflicted_commit: "3333".to_owned(),
        escalated: false,
    }
}

// R3.28: a resolution that needs approval lands only with a person's
// sign-off on its tree; any person counts, an agent's sign-off does not.
#[test]
fn a_resolution_needing_approval_needs_a_persons_signoff() {
    let policy = policy("");
    let mut resolving = input(&["src/a.rs"], Vec::new());
    resolving.change.resolutions = vec![resolved("approve", true)];
    let evaluation = policy.evaluate(&resolving);
    let unmet = rule(&evaluation, "builtin:resolution");
    assert_eq!(unmet.status, Status::Unsatisfied);
    assert_eq!(evaluation.decision, Decision::Block);
    assert!(
        unmet
            .message
            .contains("resolves conflict asg_0000000000000001 (tier approve)"),
        "{}",
        unmet.message
    );
    assert_eq!(unmet.signoff.as_ref().map(|need| need.have), Some(0));
    assert_eq!(evaluation.input.resolutions, 1);

    resolving.evidence = vec![evidence(
        "agent",
        "signoff",
        "pass",
        1,
        key("bot", "idn_00000000000000b0", "agent", "agent"),
    )];
    assert_eq!(
        rule(&policy.evaluate(&resolving), "builtin:resolution").status,
        Status::Unsatisfied,
        "an agent's sign-off does not approve"
    );
    resolving.evidence = vec![signoff("s1", "carol", "idn_000000000000000c", 1)];
    let signed = policy.evaluate(&resolving);
    let met = rule(&signed, "builtin:resolution");
    assert_eq!(met.status, Status::Satisfied, "any person approves");
    assert_eq!(met.evidence_ids, ["s1"]);
}

#[test]
fn a_resolution_without_approval_is_not_judged() {
    let policy = policy("");
    let mut resolving = input(&[], Vec::new());
    resolving.change.resolutions = vec![resolved("land", false)];
    assert_eq!(
        rule(&policy.evaluate(&resolving), "builtin:resolution").status,
        Status::NotApplicable
    );
    // An empty change (the resolution kept one side) still needs approval.
    resolving.change.resolutions.push(resolved("ask", true));
    assert_eq!(
        rule(&policy.evaluate(&resolving), "builtin:resolution").status,
        Status::Unsatisfied
    );
}

#[test]
fn a_changes_own_policy_must_load() {
    let policy = policy("");
    let broken = Policy::load(b"version = 1\n").unwrap_err();
    let mut changed = input(
        &["reef-policy.toml"],
        vec![signoff("s1", "alice", ALICE_ID, 1)],
    );
    changed.proposed_policy = ProposedPolicy {
        present: true,
        sha256: "x".to_owned(),
        diagnostics: broken,
    };
    let evaluation = policy.evaluate(&changed);
    let file = rule(&evaluation, "builtin:policy-file");
    assert_eq!(file.status, Status::Unsatisfied);
    assert!(file.message.contains("no [owners]"), "{}", file.message);
    assert_eq!(evaluation.decision, Decision::Block);
    // Deleting the file is allowed, with the owners' sign-off.
    changed.proposed_policy = ProposedPolicy::default();
    let evaluation = policy.evaluate(&changed);
    assert_eq!(
        rule(&evaluation, "builtin:policy-file").status,
        Status::NotApplicable
    );
    assert_eq!(evaluation.decision, Decision::Allow);
}

#[test]
fn a_conflicted_change_is_refused() {
    let policy = policy("");
    let mut conflicted = input(&["a"], Vec::new());
    conflicted.change.conflicted = true;
    let evaluation = policy.evaluate(&conflicted);
    assert_eq!(
        rule(&evaluation, "builtin:conflicts").status,
        Status::Unsatisfied
    );
    assert_eq!(evaluation.decision, Decision::Block);
}

#[test]
fn a_summarized_branch_needs_a_description() {
    let mut undescribed = input(&["a"], Vec::new());
    undescribed.change.description = " \n\t\n".to_owned();
    undescribed.change.id = "0123".to_owned();
    undescribed.landing.destination = "main".to_owned();
    // Without [history], or with message = "keep", it does not apply.
    for keep in [policy(""), policy("[history]\nmessage = \"keep\"\n")] {
        let evaluation = keep.evaluate(&undescribed);
        assert_eq!(
            rule(&evaluation, "builtin:description").status,
            Status::NotApplicable
        );
        assert_eq!(evaluation.decision, Decision::Allow);
    }
    let summary = policy("[history]\n");
    let evaluation = summary.evaluate(&undescribed);
    let description = rule(&evaluation, "builtin:description");
    assert_eq!(description.status, Status::Unsatisfied);
    assert!(
        description.message.contains("on main")
            && description.message.contains("reef describe 0123"),
        "{}",
        description.message
    );
    assert_eq!(evaluation.decision, Decision::Block);
    // Control and invisible characters only: still no description.
    undescribed.change.description = "\u{1b}\u{7}\u{202e}\n".to_owned();
    assert_eq!(
        rule(&summary.evaluate(&undescribed), "builtin:description").status,
        Status::Unsatisfied
    );
    // R3.17: a branch pushed to a git remote needs one under "keep" too.
    let pushed = policy("[history]\nmessage = \"keep\"\n[landing]\npush = \"origin\"\n");
    undescribed.change.description = String::new();
    assert_eq!(
        rule(&pushed.evaluate(&undescribed), "builtin:description").status,
        Status::Unsatisfied
    );
    undescribed.change.description = "Fix it\n".to_owned();
    assert_eq!(
        rule(&pushed.evaluate(&undescribed), "builtin:description").status,
        Status::Satisfied
    );
    let evaluation = summary.evaluate(&undescribed);
    assert_eq!(
        rule(&evaluation, "builtin:description").status,
        Status::Satisfied
    );
    assert_eq!(evaluation.decision, Decision::Allow);
}

// Test 6.
#[test]
fn free_rules_and_the_decision() {
    let policy = policy(
        r#"
[[rule]]
name = "off"
when = "change.empty"
expr = "false"
[[rule]]
name = "true"
expr = "change.paths.size() == 1"
[[rule]]
name = "false"
expr = "change.paths.size() == 2"
message = "two paths"
[[rule]]
name = "string"
expr = "change.id"
[[rule]]
name = "error"
expr = "change.files[3].size > 0"
"#,
    );
    let evaluation = policy.evaluate(&input(&["a"], Vec::new()));
    let names: Vec<&str> = evaluation.rules.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "builtin:input",
            "builtin:conflicts",
            "builtin:description",
            "builtin:policy-file",
            "builtin:owners",
            "builtin:resolution",
            "off",
            "true",
            "false",
            "string",
            "error"
        ]
    );
    let statuses: Vec<Status> = evaluation.rules[reef_policy::BUILTIN_RULES.len()..]
        .iter()
        .map(|r| r.status)
        .collect();
    assert_eq!(
        statuses,
        [
            Status::NotApplicable,
            Status::Satisfied,
            Status::Unsatisfied,
            Status::Error,
            Status::Error
        ]
    );
    assert_eq!(rule(&evaluation, "false").message, "two paths");
    assert_eq!(evaluation.decision, Decision::Block);
    assert_eq!(evaluation.first_blocking().unwrap().name, "false");
}

// Test 7.
#[test]
fn the_cost_bound_refuses_before_running() {
    let paths: Vec<String> = (0..100_000).map(|i| format!("src/f{i}.rs")).collect();
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let policy = policy(
        r#"
[[rule]]
name = "quadratic"
expr = "change.paths.all(a, change.paths.exists(b, a == b))"
"#,
    );
    let big = input(&refs, Vec::new());
    let started = std::time::Instant::now();
    let evaluation = policy.evaluate(&big);
    let quadratic = rule(&evaluation, "quadratic");
    assert_eq!(quadratic.status, Status::Error);
    assert!(
        quadratic.message.contains("over 1e7"),
        "{}",
        quadratic.message
    );
    // Refused, not run: the evaluation is the input's binding and no more.
    assert!(started.elapsed() < std::time::Duration::from_secs(60));
    let small = policy.evaluate(&input(&refs[..100], Vec::new()));
    assert_eq!(rule(&small, "quadratic").status, Status::Satisfied);

    // Many cheap rules over a large input reach the evaluation's total.
    let mut rules = String::new();
    for i in 0..250 {
        writeln!(
            rules,
            "[[rule]]\nname = \"r{i}\"\nexpr = \"change.paths.all(p, p != 'x')\""
        )
        .unwrap();
    }
    let many = self::policy(&rules);
    let evaluation = many.evaluate(&big);
    assert!(
        evaluation
            .rules
            .iter()
            .any(|r| r.status == Status::Satisfied)
    );
    let over = evaluation
        .rules
        .iter()
        .filter(|r| r.status == Status::Error)
        .count();
    assert!(over > 150, "{over}");
    assert!(
        evaluation
            .rules
            .iter()
            .any(|r| r.message.contains("evaluation's cost would pass 5e7"))
    );
    assert!(evaluation.cost <= reef_policy::cost::MAX_EVALUATION_COST);
}

#[test]
fn oversized_inputs_are_builtin_input_errors() {
    let policy = policy("");
    let paths: Vec<String> = (0..100_001).map(|i| format!("f{i}")).collect();
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let evaluation = policy.evaluate(&input(&refs, Vec::new()));
    assert_eq!(rule(&evaluation, "builtin:input").status, Status::Error);
    assert_eq!(evaluation.decision, Decision::Block);
}

#[test]
fn flooding_cannot_hide_trusted_evidence() {
    let policy = policy(&format!(
        "[attestors.set]\nidentities = [\"ci-main\"]\n{REQUIRE_TEST_FROM}"
    ));
    let junk = key("mallory", "idn_00000000000000ee", "person", "agent");
    let mut evidence: Vec<Evidence> = (0..2_000)
        .map(|i| evidence(&format!("j{i:04}"), "test", "pass", 2_000 + i, junk.clone()))
        .collect();
    evidence.insert(0, self::evidence("trusted", "test", "pass", 1_000, ci()));
    let mut input = input(&["a"], evidence);
    input.evidence_ignored = 3;
    let evaluation = policy.evaluate(&input);
    assert_eq!(rule(&evaluation, "tests").evidence_ids, ["trusted"]);
    assert_eq!(evaluation.input.evidence, 1_001);
    assert_eq!(evaluation.input.evidence_ignored, 1_003);
}

// Test 8.
#[test]
fn evaluations_are_deterministic() {
    let policy = policy(
        r#"
[attestors.ci]
identities = ["ci-main"]
when = "e.annotations.size() >= 0"
[[require]]
name = "tests"
kinds = ["test", "lint"]
attestors = ["ci"]
[[rule]]
name = "provenance"
expr = "provenance.all(r, r.signature == 'valid')"
[[rule]]
name = "groups"
expr = "'alice' in groups.maintainers"
"#,
    );
    let mut evidence: Vec<Evidence> = (0..30)
        .map(|i| {
            let mut e = evidence(
                &format!("e{i:02}"),
                if i % 2 == 0 { "test" } else { "lint" },
                if i % 3 == 0 { "fail" } else { "pass" },
                1_000 + (i % 5),
                ci(),
            );
            e.annotations.insert(format!("k{i}"), serde_json::json!(i));
            e.annotations
                .insert("z".to_owned(), serde_json::json!({"b": 1, "a": 2}));
            e
        })
        .collect();
    let mut provenance: Vec<Provenance> = (0..10)
        .map(|i| Provenance {
            id: format!("prv_{i}"),
            recorded_at: i % 3,
            sequence: i,
            signature: "valid".to_owned(),
            ..Provenance::default()
        })
        .collect();
    let mut base = input(&["b", "a"], evidence.clone());
    base.provenance = provenance.clone();
    let first = serde_json::to_string(&policy.evaluate(&base)).unwrap();
    for round in 0..50usize {
        evidence.rotate_left(7);
        if round % 2 == 0 {
            evidence.reverse();
        }
        provenance.rotate_left(3);
        let mut shuffled = input(
            if round % 2 == 0 {
                &["a", "b"]
            } else {
                &["b", "a"]
            },
            evidence.clone(),
        );
        shuffled.provenance = provenance.clone();
        assert_eq!(
            serde_json::to_string(&policy.evaluate(&shuffled)).unwrap(),
            first,
            "round {round}"
        );
    }
}

fn record(session: &str) -> Provenance {
    Provenance {
        session: session.to_owned(),
        signature: "valid".to_owned(),
        ..Provenance::default()
    }
}

#[test]
fn the_stack_input_is_normalized() {
    // An empty stack is the change alone, built from `change` and
    // `provenance`.
    let placed = policy(
        r#"
[[rule]]
name = "placed"
expr = 'stack.size == 1 && stack.position == 1 && stack.changes.size() == 1 && stack.changes[0].id == "c0ffee" && stack.changes[0].position == 1 && stack.changes[0].records == 2 && stack.changes[0].sessions == ["ses_1", "ses_2"]'
"#,
    );
    let mut alone = input(&["src/a.rs"], Vec::new());
    alone.provenance = vec![record("ses_2"), record("ses_1")];
    assert_eq!(
        rule(&placed.evaluate(&alone), "placed").status,
        Status::Satisfied
    );

    // A given stack has its judged entry replaced and positions set.
    let stacked_policy = policy(
        r#"
[[rule]]
name = "placed"
expr = 'stack.size == 2 && stack.position == 2 && stack.changes[0].id == "other" && stack.changes[0].position == 1 && stack.changes[0].sessions == ["ses_a", "ses_b"] && stack.changes[1].id == "c0ffee" && stack.changes[1].position == 2 && stack.changes[1].records == 1 && stack.changes[1].sessions == ["ses_3"]'
"#,
    );
    let mut stacked = input(&["src/a.rs"], Vec::new());
    stacked.provenance = vec![record("ses_3")];
    stacked.stack = Stack {
        changes: vec![
            StackChange {
                id: "other".to_owned(),
                paths: vec!["tests/a.rs".to_owned()],
                sessions: vec!["ses_b".to_owned(), "ses_a".to_owned()],
                ..StackChange::default()
            },
            StackChange {
                id: "c0ffee".to_owned(),
                records: 99,
                ..StackChange::default()
            },
        ],
        ..Stack::default()
    };
    assert_eq!(
        rule(&stacked_policy.evaluate(&stacked), "placed").status,
        Status::Satisfied
    );

    // A stack without the change, or of more than 32 changes, is an input
    // problem.
    let policy = policy("");
    let mut missing = input(&["src/a.rs"], Vec::new());
    missing.stack = Stack {
        changes: vec![StackChange {
            id: "other".to_owned(),
            ..StackChange::default()
        }],
        ..Stack::default()
    };
    let evaluated = policy.evaluate(&missing);
    let input_problem = rule(&evaluated, "builtin:input");
    assert_eq!(input_problem.status, Status::Error);
    assert!(
        input_problem.message.contains("does not contain"),
        "{}",
        input_problem.message
    );

    let mut wide = input(&["src/a.rs"], Vec::new());
    wide.stack = Stack {
        changes: (0..33)
            .map(|n| StackChange {
                id: if n == 0 {
                    "c0ffee".to_owned()
                } else {
                    format!("other-{n}")
                },
                ..StackChange::default()
            })
            .collect(),
        ..Stack::default()
    };
    let evaluated = policy.evaluate(&wide);
    let input_problem = rule(&evaluated, "builtin:input");
    assert_eq!(input_problem.status, Status::Error);
    assert!(
        input_problem.message.contains("at most 32"),
        "{}",
        input_problem.message
    );
}

const AUTHORSHIP: &str = r#"
[[independent_tests]]
name = "core-tests"
code = ["src/**"]
tests = ["tests/**"]
"#;

fn authored(client_session: &str) -> Provenance {
    Provenance {
        session: format!("ses_{client_session}"),
        client_session: client_session.to_owned(),
        signature: "valid".to_owned(),
        ..Provenance::default()
    }
}

fn member(id: &str, paths: &[&str], client_session: &str) -> StackChange {
    StackChange {
        id: id.to_owned(),
        paths: paths.iter().map(|&path| path.to_owned()).collect(),
        paths_total: i64::try_from(paths.len()).unwrap(),
        records: 1,
        sessions: vec![format!("ses_{id}")],
        client_sessions: vec![client_session.to_owned()],
        ..StackChange::default()
    }
}

fn judged(
    id: &str,
    paths: &[&str],
    provenance: Vec<Provenance>,
    changes: Vec<StackChange>,
) -> Input {
    let mut change = change(paths);
    id.clone_into(&mut change.id);
    Input {
        change,
        provenance,
        stack: Stack {
            changes,
            ..Stack::default()
        },
        ..Input::default()
    }
}

#[test]
#[expect(clippy::too_many_lines, reason = "the brief's cases in one test")]
fn independent_tests_pairs_code_and_tests_across_the_stack() {
    let table = policy(AUTHORSHIP);
    let code = member("aaaaaaaaaaaa", &["src/a.rs"], "s1");
    let tests = member("bbbbbbbbbbbb", &["tests/a.rs"], "s1");

    // Code at position 1 and tests at 2 by one client session: both are
    // blocked, each naming the other.
    let below = judged(
        "bbbbbbbbbbbb",
        &["tests/a.rs"],
        vec![authored("s1")],
        vec![code.clone(), tests.clone()],
    );
    let evaluation = table.evaluate(&below);
    let result = rule(&evaluation, "core-tests");
    assert_eq!(result.status, Status::Unsatisfied);
    assert_eq!(result.kind, reef_policy::RuleKind::IndependentTests);
    assert!(
        result.message.contains("aaaaaaaaaaaa") && result.message.contains("client session s1"),
        "{}",
        result.message
    );
    let above = judged(
        "aaaaaaaaaaaa",
        &["src/a.rs"],
        vec![authored("s1")],
        vec![code.clone(), tests.clone()],
    );
    let evaluation = table.evaluate(&above);
    let result = rule(&evaluation, "core-tests");
    assert_eq!(result.status, Status::Unsatisfied);
    assert!(
        result.message.contains("bbbbbbbbbbbb") && result.message.contains("above"),
        "{}",
        result.message
    );

    // Different client sessions: independent.
    let independent = judged(
        "bbbbbbbbbbbb",
        &["tests/a.rs"],
        vec![authored("s2")],
        vec![code.clone(), member("bbbbbbbbbbbb", &["tests/a.rs"], "s2")],
    );
    assert_eq!(
        rule(&table.evaluate(&independent), "core-tests").status,
        Status::Satisfied
    );

    // One client session, by = "workspace": independent.
    let workspace = policy(&format!("{AUTHORSHIP}by = \"workspace\"\n"));
    let one_client = judged(
        "bbbbbbbbbbbb",
        &["tests/a.rs"],
        vec![authored("s1")],
        vec![code.clone(), tests.clone()],
    );
    assert_eq!(
        rule(&workspace.evaluate(&one_client), "core-tests").status,
        Status::Satisfied
    );

    // One change touching both: never independent of itself.
    let both = judged(
        "c0ffee",
        &["src/a.rs", "tests/a.rs"],
        vec![authored("s1")],
        Vec::new(),
    );
    let evaluation = table.evaluate(&both);
    let result = rule(&evaluation, "core-tests");
    assert_eq!(result.status, Status::Unsatisfied);
    assert!(
        result.message.contains("this change touches both"),
        "{}",
        result.message
    );

    // A member with no provenance record is never independent.
    let mut unrecorded = code.clone();
    unrecorded.records = 0;
    let evaluation = table.evaluate(&judged(
        "bbbbbbbbbbbb",
        &["tests/a.rs"],
        vec![authored("s1")],
        vec![unrecorded, tests.clone()],
    ));
    let result = rule(&evaluation, "core-tests");
    assert_eq!(result.status, Status::Unsatisfied);
    assert!(
        result
            .message
            .contains("which Reef has no provenance record of"),
        "{}",
        result.message
    );

    // The judged change with no record says so.
    let evaluation = table.evaluate(&judged(
        "bbbbbbbbbbbb",
        &["tests/a.rs"],
        Vec::new(),
        vec![code.clone(), tests.clone()],
    ));
    let result = rule(&evaluation, "core-tests");
    assert_eq!(result.status, Status::Unsatisfied);
    assert!(
        result
            .message
            .contains("this change has no provenance record"),
        "{}",
        result.message
    );

    // A member whose paths the input cut is treated as touching both.
    let cut = StackChange {
        id: "bbbbbbbbbbbb".to_owned(),
        paths: (0..10_000).map(|n| format!("other/p{n:05}")).collect(),
        paths_total: 10_001,
        records: 1,
        client_sessions: vec!["s1".to_owned()],
        ..StackChange::default()
    };
    let evaluation = table.evaluate(&judged(
        "aaaaaaaaaaaa",
        &["src/a.rs"],
        vec![authored("s1")],
        vec![member("aaaaaaaaaaaa", &["src/a.rs"], "s1"), cut],
    ));
    let result = rule(&evaluation, "core-tests");
    assert_eq!(result.status, Status::Unsatisfied);
    assert!(
        result.message.contains("bbbbbbbbbbbb"),
        "{}",
        result.message
    );
    let mut whole = member("bbbbbbbbbbbb", &["other/a.rs"], "s1");
    whole.paths = vec!["other/a.rs".to_owned()];
    whole.paths_total = 1;
    assert_eq!(
        rule(
            &table.evaluate(&judged(
                "aaaaaaaaaaaa",
                &["src/a.rs"],
                vec![authored("s1")],
                vec![member("aaaaaaaaaaaa", &["src/a.rs"], "s1"), whole],
            )),
            "core-tests"
        )
        .status,
        Status::Satisfied
    );

    // A change touching neither kind does not apply; nor does a false when.
    assert_eq!(
        rule(
            &table.evaluate(&judged(
                "c0ffee",
                &["docs/a.md"],
                vec![authored("s1")],
                Vec::new(),
            )),
            "core-tests"
        )
        .status,
        Status::NotApplicable
    );
    let off = policy(&format!("{AUTHORSHIP}when = 'false'\n"));
    assert_eq!(
        rule(
            &off.evaluate(&judged(
                "c0ffee",
                &["src/a.rs", "tests/a.rs"],
                vec![authored("s1")],
                Vec::new(),
            )),
            "core-tests"
        )
        .status,
        Status::NotApplicable
    );

    // S-304: many entries over a large stack pass the evaluation's cost.
    let mut many = String::new();
    for n in 0..130 {
        let _ = write!(
            many,
            "[[independent_tests]]\nname = \"core-{n}\"\ncode = [\"src/**\"]\ntests = [\"tests/**\"]\n"
        );
    }
    let expensive = policy(&many);
    let mut large = change(&[]);
    large.id = "c0ffee".to_owned();
    large.paths = (0..100_000).map(|n| format!("src/p{n:06}")).collect();
    let members: Vec<StackChange> = (0..31)
        .map(|index| StackChange {
            id: format!("m{index}"),
            paths: (0..10_000).map(|n| format!("tests/p{n:05}")).collect(),
            paths_total: 10_000,
            records: 1,
            sessions: vec![format!("ses_m{index}")],
            ..StackChange::default()
        })
        .collect();
    let mut input = Input {
        change: large,
        provenance: vec![authored("solo")],
        stack: Stack {
            changes: members,
            ..Stack::default()
        },
        ..Input::default()
    };
    input.evidence = Vec::new();
    let evaluation = expensive.evaluate(&input);
    let first = rule(&evaluation, "core-0");
    assert_eq!(first.status, Status::Satisfied, "{}", first.message);
    let refused = evaluation
        .rules
        .iter()
        .find(|result| {
            result.name.starts_with("core-")
                && result.status == Status::Error
                && result.message.contains("cost")
        })
        .unwrap_or_else(|| panic!("no entry refused for cost: {:#?}", evaluation.rules));
    assert!(
        refused.message.contains("the evaluation's cost would pass"),
        "{}",
        refused.message
    );
}

#[test]
fn a_person_signs_off_dependent_tests() {
    let dependent = |policy: &Policy, evidence: Vec<Evidence>| {
        let mut input = judged(
            "bbbbbbbbbbbb",
            &["tests/a.rs"],
            vec![authored("s1")],
            vec![
                member("aaaaaaaaaaaa", &["src/a.rs"], "s1"),
                member("bbbbbbbbbbbb", &["tests/a.rs"], "s1"),
            ],
        );
        input.evidence = evidence;
        policy.evaluate(&input)
    };
    let person = evidence(
        "e1",
        "signoff",
        "pass",
        1_000,
        key("alice", ALICE_ID, "person", "human"),
    );
    let agent = evidence(
        "e2",
        "signoff",
        "pass",
        1_000,
        key("agent", ALICE_ID, "person", "agent"),
    );

    // Any person, with no groups: a person's sign-off satisfies the rule.
    let any = policy(AUTHORSHIP);
    let evaluation = dependent(&any, vec![person.clone()]);
    let result = rule(&evaluation, "core-tests");
    assert_eq!(result.status, Status::Satisfied);
    assert_eq!(result.evidence_ids, ["e1"]);
    assert_eq!(
        rule(&dependent(&any, vec![agent]), "core-tests").status,
        Status::Unsatisfied
    );

    // Only a member's sign-off counts with groups.
    let grouped = policy(&format!("{AUTHORSHIP}groups = [\"maintainers\"]\n"));
    assert_eq!(
        rule(&dependent(&grouped, vec![person.clone()]), "core-tests").status,
        Status::Satisfied
    );
    let bob = evidence(
        "e3",
        "signoff",
        "pass",
        1_000,
        key("bob", "idn_00000000000000b0", "person", "human"),
    );
    assert_eq!(
        rule(&dependent(&grouped, vec![bob]), "core-tests").status,
        Status::Unsatisfied
    );

    // signoff = false needs independence.
    let strict = policy(&format!("{AUTHORSHIP}signoff = false\n"));
    let evaluation = dependent(&strict, vec![person.clone()]);
    let result = rule(&evaluation, "core-tests");
    assert_eq!(result.status, Status::Unsatisfied);
    assert!(result.signoff.is_none());

    // The sign-off survives the cap, even as the oldest object.
    let mut flooded = vec![person];
    flooded.extend((0..1_500).map(|n| {
        evidence(
            &format!("t{n}"),
            "test",
            "pass",
            n + 1,
            key("ci-main", CI_ID, "ci", "executor"),
        )
    }));
    let evaluation = dependent(&any, flooded);
    let result = rule(&evaluation, "core-tests");
    assert_eq!(result.status, Status::Satisfied);
    assert_eq!(result.evidence_ids, ["e1"]);
}
