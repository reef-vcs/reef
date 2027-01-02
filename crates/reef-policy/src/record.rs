//! Judging with what only a migration's record says (ADR 0128 decision 16 and its amendment
//! of 2027-01-01).
//!
//! A result or a name known only through the record may block and never satisfies. Adding it
//! to the input and judging once cannot promise that, because a condition can turn on the
//! presence of a fact in either direction: `!evidence.exists(e, e.result == "fail")` turns
//! false with one fail more, and `evidence.exists(e, e.kind == "review")` turns true with it.
//! So such an input is judged twice, without those facts and with them, and the stricter
//! answer of the two stands in every part. An input with none is judged once.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::eval::{Decision, Evaluation, Need, RuleResult, SignoffNeed, Status};
use crate::input::{Evidence, Input};

/// The most record-only ids one message names.
const NAMED: usize = 5;

static TWICE: AtomicU64 = AtomicU64::new(0);

/// How many inputs this process has judged twice: for the test that a repository that was
/// never migrated has none.
#[doc(hidden)]
pub fn evaluated_twice() -> u64 {
    TWICE.load(Ordering::Relaxed)
}

/// An input with record-only facts, as it is judged.
pub(crate) struct Views {
    /// Without them: what checked pairs alone say.
    pub(crate) checked: Input,
    /// With them, each read as any other fact.
    pub(crate) recorded: Input,
    /// The record-only results, by evidence id.
    results: BTreeSet<String>,
    /// The provenance records named only by the record.
    records: BTreeSet<String>,
}

fn pools(input: &mut Input) -> impl Iterator<Item = &mut Vec<Evidence>> {
    std::iter::once(&mut input.evidence)
        .chain(std::iter::once(&mut input.transfer.evidence))
        .chain(
            input
                .earlier
                .iter_mut()
                .map(|version| &mut version.evidence),
        )
        .chain(input.cached.iter_mut().map(|tree| &mut tree.evidence))
}

/// `input` as it is judged twice; `None` when nothing in it is known only through the record.
pub(crate) fn views(input: &Input) -> Option<Views> {
    let results: BTreeSet<String> = input
        .evidence
        .iter()
        .chain(&input.transfer.evidence)
        .chain(input.earlier.iter().flat_map(|version| &version.evidence))
        .chain(input.cached.iter().flat_map(|tree| &tree.evidence))
        .filter(|e| e.record_only && e.result != "pass")
        .map(|e| e.id.clone())
        .collect();
    let records: BTreeSet<String> = input
        .provenance
        .iter()
        .filter(|record| !record.recorded_commit.is_empty() || !record.recorded_tree.is_empty())
        .map(|record| record.id.clone())
        .collect();
    let marked = !results.is_empty()
        || !records.is_empty()
        || input.cached.iter().any(|tree| tree.record_only);
    if !marked {
        return None;
    }
    TWICE.fetch_add(1, Ordering::Relaxed);
    let mut checked = input.clone();
    checked.cached.retain(|tree| !tree.record_only);
    for pool in pools(&mut checked) {
        pool.retain(|e| !e.record_only);
    }
    for record in &mut checked.provenance {
        record.recorded_commit.clear();
        record.recorded_tree.clear();
    }
    let mut recorded = input.clone();
    for tree in &mut recorded.cached {
        tree.record_only = false;
    }
    for pool in pools(&mut recorded) {
        // A record-only pass stays out here too: a newer one could hide a fail.
        pool.retain(|e| !(e.record_only && e.result == "pass"));
        for e in pool {
            e.record_only = false;
        }
    }
    for record in &mut recorded.provenance {
        let commit = std::mem::take(&mut record.recorded_commit);
        if !commit.is_empty() {
            record.commit = commit;
        }
        let tree = std::mem::take(&mut record.recorded_tree);
        if !tree.is_empty() {
            record.tree = tree;
        }
    }
    Some(Views {
        checked,
        recorded,
        results,
        records,
    })
}

fn rank(status: Status) -> u8 {
    match status {
        Status::NotApplicable => 0,
        Status::Satisfied => 1,
        Status::Unsatisfied => 2,
        Status::Error => 3,
    }
}

fn blocks(status: Status) -> bool {
    matches!(status, Status::Unsatisfied | Status::Error)
}

/// The stricter of the two answers, in every part. A reason that only the second gave says
/// which record-only result or record it rests on.
pub(crate) fn stricter(mut checked: Evaluation, recorded: Evaluation, views: &Views) -> Evaluation {
    if recorded.decision == Decision::Block {
        checked.decision = Decision::Block;
    }
    // One policy over one change gives the same rules in the same order.
    for (rule, other) in checked.rules.iter_mut().zip(recorded.rules) {
        merge_rule(rule, other, views);
    }
    for diagnostic in recorded.diagnostics {
        if !checked.diagnostics.contains(&diagnostic) {
            checked.diagnostics.push(diagnostic);
        }
    }
    checked.cost = checked.cost.saturating_add(recorded.cost);
    checked.input = recorded.input;
    checked.verified = recorded.verified;
    // The reports of what carried and what was reused: a rule applies where it does in both.
    for (version, other) in checked.earlier.iter_mut().zip(recorded.earlier) {
        for (rule, second) in version.rules.iter_mut().zip(other.rules) {
            if rule.applies && !second.applies {
                *rule = second;
            }
        }
    }
    let first = std::mem::replace(&mut checked.cached, recorded.cached);
    for tree in &mut checked.cached {
        if let Some(seen) = first.iter().find(|seen| seen.commit == tree.commit) {
            for (selection, other) in tree.selections.iter_mut().zip(&seen.selections) {
                selection.reused = selection.reused.min(other.reused);
                if selection.applies && !other.applies {
                    selection.applies = false;
                    selection.why.clone_from(&other.why);
                }
            }
        }
    }
    checked
}

fn merge_rule(rule: &mut RuleResult, other: RuleResult, views: &Views) {
    let more = blocks(other.status)
        && (rank(other.status) > rank(rule.status)
            || other.missing != rule.missing
            || other.failed != rule.failed
            || other.signoff != rule.signoff
            || other.message != rule.message);
    let named = more.then(|| named(&other, views));
    if more && !blocks(rule.status) {
        rule.message.clone_from(&other.message);
    } else if more {
        // Each reason once.
        let mut parts: Vec<&str> = rule.message.split("; ").filter(|p| !p.is_empty()).collect();
        for part in other.message.split("; ").filter(|p| !p.is_empty()) {
            if !parts.contains(&part) {
                parts.push(part);
            }
        }
        rule.message = parts.join("; ");
    }
    if rank(other.status) > rank(rule.status) {
        rule.status = other.status;
    }
    if let Some(named) = named {
        if !rule.message.is_empty() {
            rule.message.push_str("; ");
        }
        rule.message.push_str(&named);
    }
    for path in other.paths {
        if !rule.paths.contains(&path) && rule.paths.len() < crate::MAX_REPORTED_PATHS {
            rule.paths.push(path);
        }
    }
    rule.paths_total = rule.paths_total.max(other.paths_total);
    for need in other.missing {
        merge_missing(&mut rule.missing, need);
    }
    for need in other.failed {
        if !rule.failed.contains(&need) {
            rule.failed.push(need);
        }
    }
    rule.signoff = match (rule.signoff.take(), other.signoff) {
        (Some(one), Some(two)) => Some(merge_signoff(one, &two)),
        (one, two) => one.or(two),
    };
    for id in other.evidence_ids {
        if !rule.evidence_ids.contains(&id) {
            rule.evidence_ids.push(id);
        }
    }
    for pair in other.transferred {
        if !rule.transferred.contains(&pair) {
            rule.transferred.push(pair);
        }
    }
}

/// What a reason only the second judgment gave rests on: the record-only results its failed
/// needs name, else every one of them, since a condition does not say which it read.
fn named(other: &RuleResult, views: &Views) -> String {
    let short = |ids: Vec<&String>| {
        let mut text = ids
            .iter()
            .take(NAMED)
            .map(|id| id.chars().take(12).collect::<String>())
            .collect::<Vec<_>>()
            .join(", ");
        if ids.len() > NAMED {
            let _ = write!(text, " and {} more", ids.len() - NAMED);
        }
        text
    };
    let failed: Vec<&String> = other
        .failed
        .iter()
        .flat_map(|need| &need.evidence_ids)
        .filter(|id| views.results.contains(*id))
        .collect();
    let results = if failed.is_empty() {
        views.results.iter().collect()
    } else {
        failed
    };
    if !results.is_empty() {
        format!("from a record-only result: {}", short(results))
    } else if !views.records.is_empty() {
        format!(
            "from a record-only provenance record: {}",
            short(views.records.iter().collect())
        )
    } else {
        "from a record-only result on a tree the migration's record names".to_owned()
    }
}

fn merge_missing(needs: &mut Vec<Need>, other: Need) {
    let Some(need) = needs
        .iter_mut()
        .find(|need| need.kind == other.kind && need.target == other.target)
    else {
        needs.push(other);
        return;
    };
    need.rejected_total = need.rejected_total.max(other.rejected_total);
    for rejected in other.rejected {
        if need.rejected.len() < crate::MAX_REJECTED
            && !need
                .rejected
                .iter()
                .any(|seen| seen.evidence_id == rejected.evidence_id)
        {
            need.rejected.push(rejected);
        }
    }
}

/// The more that is asked and the less that is had.
fn merge_signoff(mut one: SignoffNeed, two: &SignoffNeed) -> SignoffNeed {
    one.count = one.count.max(two.count);
    one.have = one.have.min(two.have);
    one.signed_by.retain(|who| two.signed_by.contains(who));
    one
}
