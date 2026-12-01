//! R3.20's `[budgets]`, the `budget` input and `builtin:budget`: the caps
//! a change's executor time reaches, the raise that lifts them, and the
//! figures the rule reports.

#![allow(missing_docs)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use reef_policy::input::{Evidence, Key};
use reef_policy::{
    BUDGET_RULE, BUILTIN_RULES, Budget, Cap, Decision, Evaluation, Input, Policy, RuleResult,
    Status,
};

const ALICE_ID: &str = "idn_0000000000000001";
const CI_ID: &str = "idn_00000000000000c1";
const AUTHORITY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

const HEAD: &str = r#"
version = 1
[owners]
identities = ["alice"]

[attestors.ci]
identities = ["ci-main"]
identity_kinds = ["ci"]

[[require]]
name = "checks"
kinds = ["test"]
attestors = ["ci"]
"#;

const BUDGETS: &str = r#"
[budgets]
proposal = "1h"
agent = "2h"
repository = "4h"
"#;

fn policy(body: &str) -> Policy {
    let text = format!("{HEAD}{body}");
    Policy::load(text.as_bytes()).unwrap_or_else(|errors| panic!("{text}\n{errors:#?}"))
}

fn budgets() -> Policy {
    policy(BUDGETS)
}

/// A person's or a CI identity's bound key, as a certificate names it.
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

fn raise(actor: &str) -> Evidence {
    Evidence {
        id: "ev_raise".to_owned(),
        kind: reef_policy::BUDGET_KIND.to_owned(),
        result: "pass".to_owned(),
        started_at: 10,
        finished_at: 15,
        added_at: 20,
        key: key("alice", ALICE_ID, "person", actor),
        ..Evidence::default()
    }
}

fn minutes(n: i64) -> i64 {
    n * 60_000
}

/// The input with a measured budget: `proposal_ms`, an agent label and its
/// time, and the repository's time.
fn measured(proposal_ms: i64, agent: &str, agent_ms: i64, repository_ms: i64) -> Input {
    Input {
        budget: Budget {
            measured: true,
            proposal_ms,
            agent: agent.to_owned(),
            agent_ms,
            repository_ms,
        },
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

// Test 1.
#[test]
fn under_every_cap_is_satisfied_with_the_figures() {
    let policy = budgets();
    let input = measured(minutes(30), "beta", minutes(65), minutes(180));
    let evaluation = policy.evaluate(&input);
    let budget = rule(&evaluation, BUDGET_RULE);
    assert_eq!(budget.status, Status::Satisfied, "{budget:#?}");
    assert_eq!(
        budget.message,
        "proposal 30m of 1h, agent beta 1h 5m of 2h, repository 3h of 4h"
    );
    let names: Vec<&str> = evaluation
        .rules
        .iter()
        .map(|rule| rule.name.as_str())
        .collect();
    assert_eq!(
        names[..BUILTIN_RULES.len()].to_vec(),
        BUILTIN_RULES.to_vec()
    );
    assert_eq!(names[BUILTIN_RULES.len()], BUDGET_RULE);
}

// Test 2.
#[test]
fn a_spent_proposal_cap_blocks_with_a_need_per_cap() {
    let policy = budgets();
    let input = measured(minutes(60), "beta", minutes(65), minutes(240));
    let evaluation = policy.evaluate(&input);
    let budget = rule(&evaluation, BUDGET_RULE);
    assert_eq!(budget.status, Status::Unsatisfied, "{budget:#?}");
    let targets: Vec<&str> = budget
        .missing
        .iter()
        .map(|need| need.target.as_str())
        .collect();
    assert_eq!(targets, ["proposal", "repository"]);
    assert!(
        budget
            .missing
            .iter()
            .all(|need| need.kind == reef_policy::BUDGET_KIND)
    );
    let signoff = budget.signoff.as_ref().expect("the raise it needs");
    assert_eq!(signoff.kinds, [reef_policy::BUDGET_KIND]);
    assert_eq!(signoff.count, 1);
    assert_eq!(evaluation.decision, Decision::Block);
    assert!(budget.message.contains("proposal 1h of 1h"), "{budget:#?}");
    assert!(
        budget.message.contains("reef evidence add --kind budget"),
        "{budget:#?}"
    );
}

// Test 3.
#[test]
fn a_person_has_no_agent_cap() {
    let evaluation = budgets().evaluate(&measured(minutes(30), "", minutes(600), minutes(180)));
    let budget = rule(&evaluation, BUDGET_RULE);
    assert_eq!(budget.status, Status::Satisfied, "{budget:#?}");
    assert!(!budget.message.contains("agent"), "{budget:#?}");
}

// Test 4.
#[test]
fn an_unmeasured_budget_is_not_applicable() {
    let mut input = measured(minutes(600), "beta", minutes(600), minutes(600));
    input.budget.measured = false;
    let evaluation = budgets().evaluate(&input);
    assert_eq!(rule(&evaluation, BUDGET_RULE).status, Status::NotApplicable);
}

// Test 5.
#[test]
fn no_table_no_rule() {
    let evaluation = policy("").evaluate(&measured(minutes(600), "beta", 0, 0));
    assert!(evaluation.rules.iter().all(|rule| rule.name != BUDGET_RULE));
    let names: Vec<&str> = evaluation
        .rules
        .iter()
        .map(|rule| rule.name.as_str())
        .collect();
    let mut expected = BUILTIN_RULES.to_vec();
    expected.push("checks");
    assert_eq!(names, expected);
}

// Test 6.
#[test]
fn a_persons_raise_on_the_tree_lifts_every_cap() {
    let spent = measured(minutes(60), "beta", minutes(65), minutes(60));
    let mut input = spent.clone();
    input.evidence = vec![raise("human")];
    let evaluation = budgets().evaluate(&input);
    let budget = rule(&evaluation, BUDGET_RULE);
    assert_eq!(budget.status, Status::Satisfied, "{budget:#?}");
    assert_eq!(budget.evidence_ids, ["ev_raise"]);
    assert!(
        budget.message.contains("raised for this tree by"),
        "{budget:#?}"
    );

    let mut agents = spent.clone();
    agents.evidence = vec![raise("agent")];
    assert_eq!(
        rule(&budgets().evaluate(&agents), BUDGET_RULE).status,
        Status::Unsatisfied
    );

    let verified = policy(&format!("{BUDGETS}presence = \"user_verified\"\n"));
    let mut unverified = spent;
    unverified.evidence = vec![raise("human")];
    assert_eq!(
        rule(&verified.evaluate(&unverified), BUDGET_RULE).status,
        Status::Unsatisfied
    );
}

// Test 7.
#[test]
fn cel_reads_budget() {
    let policy = policy(&format!(
        "{BUDGETS}\n[[rule]]\nname = \"cheap\"\nexpr = 'budget.proposal_ms < 600000'\n"
    ));
    assert!(policy.reads_budget());
    let evaluation = policy.evaluate(&measured(minutes(30), "", 0, 0));
    assert_eq!(rule(&evaluation, "cheap").status, Status::Unsatisfied);
    assert!(!budgets().reads_budget());

    let spent = measured(minutes(60), "beta", minutes(65), minutes(240));
    assert_eq!(
        budgets().budgets().expect("the table").spent(&spent.budget),
        [Cap::Proposal, Cap::Repository]
    );
}

// Test 8.
#[test]
fn a_raise_is_kept_under_the_evidence_cap() {
    let spent = measured(minutes(60), "beta", 0, 0);
    let mut input = spent;
    input.evidence = (0..1_100)
        .map(|index| Evidence {
            id: format!("ev_junk_{index:04}"),
            kind: "note".to_owned(),
            result: "pass".to_owned(),
            added_at: i64::from(index),
            key: key("ci-main", CI_ID, "ci", "executor"),
            ..Evidence::default()
        })
        .collect();
    let mut raise = raise("human");
    raise.added_at = 10_000;
    input.evidence.push(raise);
    let evaluation = budgets().evaluate(&input);
    let budget = rule(&evaluation, BUDGET_RULE);
    assert_eq!(budget.status, Status::Satisfied, "{budget:#?}");
    assert_eq!(budget.evidence_ids, ["ev_raise"]);
}

// The policy names the rule it reports: `builtin:budget` with the table,
// seventh in `rule_names` as in an evaluation, and absent without it.
#[test]
fn rule_names_report_the_budget_rule() {
    let capped = budgets();
    let mut expected = BUILTIN_RULES.to_vec();
    expected.push(BUDGET_RULE);
    expected.push("checks");
    assert_eq!(capped.rule_names(), expected);
    let evaluation = capped.evaluate(&measured(minutes(30), "beta", 0, 0));
    let evaluated: Vec<&str> = evaluation
        .rules
        .iter()
        .map(|rule| rule.name.as_str())
        .collect();
    assert_eq!(evaluated[BUILTIN_RULES.len()], BUDGET_RULE);
    assert!(
        policy("")
            .rule_names()
            .iter()
            .all(|name| name != BUDGET_RULE)
    );
}
