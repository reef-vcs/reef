//! Priority (R3.21, ADR 0096): what a destination's `[priority]` table adds
//! to a change's place in the landing queue, and whether a person waits on
//! it.
//!
//! Priority never admits or blocks anything. A rule that errors adds
//! nothing and is reported in [`PriorityDecision::errors`], because a
//! policy that cannot say what a change is worth must not fail closed and
//! stop it landing.

use crate::env;
use crate::format::{DEFAULT_HUMAN_PRIORITY, PRIORITY, Policy};
use crate::input::Input;

/// What one landing or proposal's priority is, from the policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriorityDecision {
    /// `[priority] human`: what a person's wait adds.
    pub human: i64,
    /// The sum of every matching `[[priority.rule]]`'s `add`, clamped to
    /// [`PRIORITY`].
    pub add: i64,
    /// The indexes of the `[[priority.rule]]` entries that added.
    pub rules: Vec<u32>,
    /// The rules that errored; each added nothing.
    pub errors: Vec<String>,
    /// Whether a person signed the change off: a `pass` evidence object of
    /// one of the policy's sign-off kinds, from a bound human person key.
    pub signed_off: bool,
}

impl Default for PriorityDecision {
    fn default() -> Self {
        Self {
            human: DEFAULT_HUMAN_PRIORITY,
            add: 0,
            rules: Vec::new(),
            errors: Vec::new(),
            signed_off: false,
        }
    }
}

impl Policy {
    /// What this policy adds to `input`'s priority: the `human` a person's
    /// wait is worth, the sum of every matching `[[priority.rule]]`, and
    /// whether a person signed it off.
    ///
    /// A rule matches when its path filter covers the change's paths (or it
    /// names none) and its `when` holds. Every matching rule adds; a rule
    /// that errors adds nothing and is reported.
    pub fn priority(&self, input: &Input) -> PriorityDecision {
        // A priority neither blocks nor satisfies: what only a migration's record says stays
        // out of it.
        let views = crate::record::views(input);
        let input = views.as_ref().map_or(input, |views| &views.checked);
        env::on_policy_stack(|| self.priority_here(input)).unwrap_or_default()
    }

    fn priority_here(&self, input: &Input) -> PriorityDecision {
        let kinds = self.signoff_kinds();
        let signed_off = input.evidence.iter().any(|evidence| {
            evidence.result == "pass"
                && evidence.key.status == "bound"
                && evidence.key.actor == "human"
                && evidence.key.identity_kind == "person"
                && kinds.contains(evidence.kind.as_str())
        });
        let mut decision = PriorityDecision {
            human: self.priority.human,
            signed_off,
            ..PriorityDecision::default()
        };
        if self.priority.rules.is_empty() {
            return decision;
        }
        let mut evaluator = self.prepare(input);
        let mut add = 0i64;
        for (index, rule) in self.priority.rules.iter().enumerate() {
            if !rule.filter.applies(&input.change.paths) {
                continue;
            }
            match evaluator.condition(rule.when.as_ref()) {
                Ok(false) => {}
                Ok(true) => {
                    add = add.saturating_add(rule.add);
                    decision
                        .rules
                        .push(u32::try_from(index).unwrap_or(u32::MAX));
                }
                Err(error) => decision
                    .errors
                    .push(format!("priority.rule[{index}].when: {error}")),
            }
        }
        decision.add = add.clamp(*PRIORITY.start(), *PRIORITY.end());
        decision
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{Change, Evidence, File, Key};

    const BASE: &str = "version = 1\n[owners]\nidentities = [\"alice\"]\n";

    fn policy(body: &str) -> Policy {
        let text = format!("{BASE}{body}");
        Policy::load(text.as_bytes()).unwrap_or_else(|errors| panic!("{text}\n{errors:#?}"))
    }

    fn change(paths: &[&str], description: &str) -> Change {
        Change {
            id: "c0ffee".to_owned(),
            commit: "1111".to_owned(),
            tree: "2222".to_owned(),
            description: description.to_owned(),
            paths: paths.iter().map(|&path| path.to_owned()).collect(),
            files: paths
                .iter()
                .map(|&path| File {
                    path: path.to_owned(),
                    status: "modified".to_owned(),
                    ..File::default()
                })
                .collect(),
            ..Change::default()
        }
    }

    fn input(paths: &[&str], description: &str, evidence: Vec<Evidence>) -> Input {
        Input {
            change: change(paths, description),
            evidence,
            ..Input::default()
        }
    }

    fn key(status: &str, kind: &str, actor: &str) -> Key {
        Key {
            id: "key".to_owned(),
            status: status.to_owned(),
            identity: "alice".to_owned(),
            identity_id: "idn_0000000000000001".to_owned(),
            identity_kind: kind.to_owned(),
            actor: actor.to_owned(),
            ..Key::default()
        }
    }

    fn evidence(kind: &str, result: &str, key: Key) -> Evidence {
        Evidence {
            id: "e1".to_owned(),
            kind: kind.to_owned(),
            result: result.to_owned(),
            added_at: 1,
            key,
            ..Evidence::default()
        }
    }

    // Test 1.
    #[test]
    fn defaults_without_a_table() {
        let decision = policy("").priority(&input(&["a.txt"], "", Vec::new()));
        assert_eq!(decision.human, 100);
        assert_eq!(decision.add, 0);
        assert_eq!(decision.rules, [] as [u32; 0]);
        assert_eq!(decision.errors, [] as [String; 0]);
        assert!(!decision.signed_off);
    }

    // Test 2.
    #[test]
    fn matching_rules_add_up() {
        let adding = policy(
            "[[priority.rule]]\npaths = [\"hot/**\"]\nadd = 50\n\
             [[priority.rule]]\nwhen = 'change.description.startsWith(\"fix\")'\nadd = 20\n\
             [[priority.rule]]\npaths = [\"docs/**\"]\nadd = -30\n",
        );
        let decision = adding.priority(&input(&["hot/a.txt"], "fix it", Vec::new()));
        assert_eq!(
            (decision.add, decision.rules.as_slice()),
            (70, [0, 1].as_slice())
        );
        let clamped = policy("[[priority.rule]]\nadd = 900\n[[priority.rule]]\nadd = 900\n");
        assert_eq!(
            clamped.priority(&input(&["a.txt"], "", Vec::new())).add,
            1_000
        );
    }

    // Test 3.
    #[test]
    fn a_when_that_errors_adds_nothing() {
        let adding = policy(
            "[[priority.rule]]\nwhen = 'change.paths[5] == \"x\"'\nadd = 40\n\
             [[priority.rule]]\npaths = [\"**\"]\nadd = 10\n",
        );
        let decision = adding.priority(&input(&["a.txt"], "", Vec::new()));
        assert_eq!(decision.add, 10);
        assert_eq!(decision.rules.as_slice(), [1]);
        assert_eq!(decision.errors.len(), 1, "{decision:?}");
        assert!(decision.errors[0].starts_with("priority.rule[0].when: "));
    }

    // Test 4.
    #[test]
    fn only_a_person_signoff_counts() {
        let policy = policy("");
        let signed = |result: &str, key: Key, kind: &str| {
            policy
                .priority(&input(&["a.txt"], "", vec![evidence(kind, result, key)]))
                .signed_off
        };
        assert!(signed("pass", key("bound", "person", "human"), "signoff"));
        assert!(!signed("fail", key("bound", "person", "human"), "signoff"));
        assert!(!signed("pass", key("bound", "person", "agent"), "signoff"));
        assert!(!signed(
            "pass",
            key("revoked", "person", "human"),
            "signoff"
        ));
        assert!(!signed("pass", key("bound", "ci", "human"), "signoff"));
        assert!(!signed("pass", key("bound", "person", "human"), "test"));
    }
}
