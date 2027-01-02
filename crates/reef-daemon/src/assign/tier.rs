//! Resolution tiers and attempt caps (R3.28, ADR 0082; `docs/conflicts.md`,
//! "Tiers and attempts").
//!
//! Policy gives each assignment's conflict a tier (`land`, `approve`,
//! `ask`) and an attempt cap ([`TierColumns`], looked up by the follower).
//! An attempt is one resolver's turn: it starts when a resolver is handed
//! the conflict (its default owner, a claim, an assignment, a reopen), and
//! the same agent carrying on (followed, returned) is the same attempt.
//! A hand-off that would start an attempt the tier or the cap does not
//! allow leaves the conflict `blocked` for a person ([`blocked`]); a
//! person's go-ahead ([`grant`]) lets it go on. When the conflict goes,
//! [`approval`] says whether landing the resolution needs a person's
//! sign-off, which `builtin:resolution` enforces at the gate.

use reef_policy::{DEFAULT_ATTEMPTS, DEFAULT_TIER, Tier};

use super::{Reason, State};
use crate::db::{AssignmentRow, OwnerColumns, TierColumns};
use crate::model::Timestamp;

/// The most attempts one grant adds.
pub const MAX_GRANT: u32 = 20;

/// Why a new attempt cannot start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Block {
    /// The tier is `ask`, and no person gave the go-ahead.
    Ask,
    /// The attempts are used up.
    Attempts,
    /// Its resolver escalated it (R3.29): the sides disagree on what to
    /// build, and a person decides.
    Intent,
}

impl Block {
    /// The reason a blocked row records.
    pub fn reason(self) -> Reason {
        match self {
            Block::Ask => Reason::Ask,
            Block::Attempts => Reason::Attempts,
            Block::Intent => Reason::Intent,
        }
    }

    /// Its name in errors: `ask`, `attempts` or `intent`.
    pub fn as_str(self) -> &'static str {
        match self {
            Block::Ask => "ask",
            Block::Attempts => "attempts",
            Block::Intent => "intent",
        }
    }
}

/// `row`'s tier: as looked up, else the default a policy without
/// `[conflicts]` gives.
pub fn tier_of(row: &AssignmentRow) -> Tier {
    row.tier
        .tier
        .as_deref()
        .and_then(Tier::parse)
        .unwrap_or(DEFAULT_TIER)
}

/// The attempts `row` allows: the policy's cap plus what people granted.
pub fn limit(row: &AssignmentRow) -> u32 {
    let cap = row
        .tier
        .cap
        .unwrap_or(u32::try_from(DEFAULT_ATTEMPTS).unwrap_or(3));
    cap.saturating_add(row.granted)
}

/// The escalation is waiting: a resolver escalated it and no person gave
/// the go-ahead since (R3.29).
fn escalated(row: &AssignmentRow) -> bool {
    row.intent
        .at
        .is_some_and(|at| row.go_ahead_at.is_none_or(|go| go < at))
}

/// Why `row` cannot start a new attempt, if it cannot.
pub fn blocked(row: &AssignmentRow) -> Option<Block> {
    // A missing dependency and an undone operation have no files and no
    // sides: no tier, no cap (R3.11, R3.26).
    if row.kind == super::KIND_DEPENDENCY || row.kind == super::KIND_UNDONE {
        return None;
    }
    // The escalation comes before the tier: a land or allowed conflict
    // waits alike until a person answers (R3.29).
    if escalated(row) {
        return Some(Block::Intent);
    }
    if tier_of(row) == Tier::Ask && row.go_ahead_at.is_none() {
        Some(Block::Ask)
    } else if row.attempts >= limit(row) {
        Some(Block::Attempts)
    } else {
        None
    }
}

/// Whether `row` moving to `to` for `reason`, owned by `owner`, starts an
/// attempt: a resolver handed the conflict. The same session keeping it (a
/// priority change) and the same agent carrying on (followed, returned)
/// do not.
pub fn starts_attempt(
    row: &AssignmentRow,
    to: State,
    reason: Reason,
    owner: &OwnerColumns,
) -> bool {
    // An escalation's go-ahead to the session that escalated it is the same
    // attempt (R3.29). A row that later waits for a person for another
    // reason is not the escalation's: a person's grant there is a new turn,
    // as it is for any row out of attempts.
    if row.state == State::Blocked.as_str()
        && row.reason == Reason::Intent.as_str()
        && row
            .intent
            .session_id
            .as_deref()
            .is_some_and(|session| Some(session) == owner.session_id.as_deref())
    {
        return false;
    }
    to == State::Assigned
        && matches!(
            reason,
            Reason::Default | Reason::Claimed | Reason::Assigned | Reason::Allowed
        )
        && !(row.state == State::Assigned.as_str() && row.owner.session_id == owner.session_id)
}

/// Where the follower's hand-off of `row` to `to` for `reason` lands: the
/// same, or `blocked` when it would start an attempt, or fill the queue
/// with one, that the tier or the cap does not allow. The owner it would
/// have gone to is kept either way.
pub fn hand_off(
    row: &AssignmentRow,
    to: State,
    reason: Reason,
    owner: &OwnerColumns,
) -> (State, Reason) {
    let gated = starts_attempt(row, to, reason, owner) || to == State::Queued;
    match blocked(row) {
        Some(block) if gated => (State::Blocked, block.reason()),
        _ => (to, reason),
    }
}

/// A person's go-ahead on `row` (`identity`, at `at`): records it, and adds
/// `attempts` (when given), or one when the row is out of attempts, so the
/// next hand-off may start one.
pub fn grant(
    row: &mut AssignmentRow,
    identity: Option<&str>,
    attempts: Option<u32>,
    at: Timestamp,
) {
    row.go_ahead_identity_id = identity.map(str::to_owned);
    row.go_ahead_at = Some(at);
    let add = match attempts {
        Some(n) => n,
        None if row.attempts >= limit(row) => 1,
        None => 0,
    };
    if row.attempts > limit(row) {
        // Attempts started past the limit (a person's assignments) are
        // granted first, so `add` is room for new ones.
        row.granted = row.granted.saturating_add(row.attempts - limit(row));
    }
    row.granted = row.granted.saturating_add(add);
}

/// What the provenance record that names a resolving commit says of who wrote it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolver<'a> {
    /// No record names it.
    Unrecorded,
    /// The actor of the session whose record names it.
    Actor(&'a str),
    /// A record that only a migration's record ties to the commit (ADR 0128 decision 16):
    /// there is one, and it never makes a person of anyone.
    RecordOnly,
}

/// Whether landing a resolution of `row` (as it was when the conflict
/// went) needs a person's sign-off: not when a person resolved it (the
/// resolving session's actor is `human`, or the conflict was taken and no
/// record says an agent's session wrote the resolution); otherwise when the
/// tier is not `land`, or the conflict was blocked when it was resolved, or
/// its resolver escalated it (R3.29): escalating means "ask first", and the
/// sign-off is where a person checks the resolver built what they decided.
pub fn approval(row: &AssignmentRow, resolver: Resolver<'_>) -> bool {
    let taken = row.state == State::Taken.as_str();
    let by_person = match resolver {
        Resolver::Unrecorded => taken,
        Resolver::Actor(actor) => actor == "human" || (taken && actor != "agent"),
        Resolver::RecordOnly => false,
    };
    !by_person
        && (tier_of(row) != Tier::Land
            || row.state == State::Blocked.as_str()
            || row.intent.at.is_some())
}

/// How strict a tier is.
fn rank(tier: Option<&str>) -> u8 {
    match tier.and_then(Tier::parse) {
        Some(Tier::Land) => 0,
        Some(Tier::Approve) | None => 1,
        Some(Tier::Ask) => 2,
    }
}

/// `looked`, a fresh lookup, kept against `old`, what the row held. Under
/// the same policy, a conflict that narrows (the resolver fixed the files a
/// strict rule covers first) never lowers its tier nor raises its cap: the
/// resolver's own progress must not lift a requirement (S-230). A first
/// lookup, another policy, or one replacing a failed lookup takes `looked`.
pub fn merged(old: &TierColumns, looked: TierColumns) -> TierColumns {
    if old.tier.is_none() || old.error.is_some() || old.policy_sha256 != looked.policy_sha256 {
        return looked;
    }
    let mut kept = if rank(looked.tier.as_deref()) > rank(old.tier.as_deref()) {
        looked.clone()
    } else {
        old.clone()
    };
    kept.cap = match (old.cap, looked.cap) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    kept.conflict_id = looked.conflict_id;
    kept.policy_commit = looked.policy_commit;
    kept.at = looked.at;
    kept
}

/// `columns` for `tier` and `attempts` from rule `rule` of the policy
/// `sha256` at `commit`, looked up for `conflict_id` at `at`.
pub fn decided(
    decision: Result<reef_policy::ConflictDecision, String>,
    commit: &str,
    sha256: Option<&str>,
    conflict_id: &str,
    at: Timestamp,
) -> TierColumns {
    let (tier, cap, rule, error) = match decision {
        Ok(decision) => (
            decision.tier,
            u32::try_from(decision.attempts.max(0)).unwrap_or(u32::MAX),
            decision.rule,
            None,
        ),
        Err(error) => (
            Tier::Ask,
            u32::try_from(DEFAULT_ATTEMPTS).unwrap_or(3),
            None,
            Some(error),
        ),
    };
    TierColumns {
        tier: Some(tier.as_str().to_owned()),
        cap: Some(cap),
        rule,
        conflict_id: Some(conflict_id.to_owned()),
        policy_commit: Some(commit.to_owned()),
        policy_sha256: sha256.map(str::to_owned),
        error,
        at: Some(at),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::IntentColumns;
    use crate::model::RepoId;

    fn row(state: State, tier: &str, attempts: u32) -> AssignmentRow {
        AssignmentRow {
            repo_id: RepoId::generate(),
            id: "asg_0000000000000001".to_owned(),
            change_id: "c".to_owned(),
            kind: "tree".to_owned(),
            commit_id: "1".to_owned(),
            conflict_id: "cfl".to_owned(),
            first_conflict_id: "cfl".to_owned(),
            introduced: 1,
            files_total: 1,
            state: state.as_str().to_owned(),
            reason: Reason::Default.as_str().to_owned(),
            owner: owner("ses_a"),
            priority: 0,
            queued_at: None,
            claims: 0,
            events: 1,
            opened_at: Timestamp(0),
            updated_at: Timestamp(0),
            conflict_changed_at: Timestamp(0),
            closed_at: None,
            closed_commit_id: None,
            resolved_session_id: None,
            tier: TierColumns {
                tier: Some(tier.to_owned()),
                cap: Some(2),
                ..TierColumns::default()
            },
            attempts,
            granted: 0,
            go_ahead_identity_id: None,
            go_ahead_at: None,
            approval: false,
            intent: IntentColumns::default(),
        }
    }

    fn owner(session: &str) -> OwnerColumns {
        OwnerColumns {
            session_id: Some(session.to_owned()),
            ..OwnerColumns::default()
        }
    }

    /// `row` escalated by `session` at `at`, with `go_ahead` when a person
    /// gave one.
    fn escalated_row(
        state: State,
        tier: &str,
        attempts: u32,
        session: &str,
        at: i64,
        go_ahead: Option<i64>,
    ) -> AssignmentRow {
        let mut r = row(state, tier, attempts);
        r.intent = IntentColumns {
            at: Some(Timestamp(at)),
            session_id: Some(session.to_owned()),
            escalations: 1,
            ..IntentColumns::default()
        };
        r.go_ahead_at = go_ahead.map(Timestamp);
        if state == State::Blocked {
            Reason::Intent.as_str().clone_into(&mut r.reason);
        }
        r
    }

    /// R3.29 test 1: an escalated conflict waits, whatever its tier, until a
    /// person's go-ahead after it.
    #[test]
    #[allow(clippy::too_many_lines, reason = "one row per case of the table")]
    fn blocked_table() {
        use Reason as R;
        // (row, expected block)
        let rows = [
            // Escalated: `land`, `approve`, and `ask` with an earlier go-ahead
            // all wait for a person, under their cap.
            (
                escalated_row(State::Blocked, "land", 1, "ses_a", 10, None),
                Some(Block::Intent),
            ),
            (
                escalated_row(State::Blocked, "approve", 1, "ses_a", 10, None),
                Some(Block::Intent),
            ),
            (
                escalated_row(State::Blocked, "ask", 1, "ses_a", 10, Some(5)),
                Some(Block::Intent),
            ),
            // A person's go-ahead after it lets it go on.
            (
                escalated_row(State::Assigned, "land", 1, "ses_a", 10, Some(10)),
                None,
            ),
            (
                escalated_row(State::Assigned, "approve", 1, "ses_a", 10, Some(20)),
                None,
            ),
            // At the cap the earlier go-ahead is not enough for an attempt.
            (
                escalated_row(State::Blocked, "land", 2, "ses_a", 10, Some(5)),
                Some(Block::Intent),
            ),
            (
                escalated_row(State::Blocked, "land", 2, "ses_a", 10, Some(20)),
                Some(Block::Attempts),
            ),
            // Intent outranks an ask tier and a used-up cap.
            (
                escalated_row(State::Blocked, "ask", 2, "ses_a", 10, None),
                Some(Block::Intent),
            ),
            // Not escalated: the tier decides, as R3.28 made it.
            (row(State::Blocked, "ask", 0), Some(Block::Ask)),
            (row(State::Blocked, "land", 2), Some(Block::Attempts)),
            (row(State::Assigned, "land", 1), None),
            // A dependency or an undone operation has no sides to disagree
            // on: never an escalation's block.
        ];
        for (r, expected) in rows {
            assert_eq!(
                blocked(&r),
                expected,
                "{:?} {} {} {}/{}",
                State::parse(&r.state),
                tier_of(&r).as_str(),
                r.attempts,
                limit(&r),
                escalation_desc(&r)
            );
        }
        for kind in [super::super::KIND_DEPENDENCY, super::super::KIND_UNDONE] {
            let mut r = escalated_row(State::Blocked, "ask", 2, "ses_a", 10, None);
            kind.clone_into(&mut r.kind);
            assert_eq!(blocked(&r), None, "{kind}");
        }
        assert_eq!(Block::Intent.reason(), R::Intent);
        assert_eq!(Block::Intent.as_str(), "intent");
    }

    /// R3.29 finding: an escalated conflict that later waits for a person out
    /// of attempts is no longer the escalation's block, so a person's grant
    /// starts a real attempt, even for the session that escalated it.
    #[test]
    fn a_grant_after_a_spent_escalation_starts_an_attempt() {
        let mut r = escalated_row(State::Blocked, "land", 2, "ses_a", 10, Some(20));
        Reason::Attempts.as_str().clone_into(&mut r.reason);
        assert_eq!(r.attempts, limit(&r));
        assert_eq!(blocked(&r), Some(Block::Attempts));
        // The person's allow, as `assign` writes it: the go-ahead and the
        // attempt that pays for the next turn.
        grant(&mut r, Some("idn_1"), None, Timestamp(30));
        assert_eq!(blocked(&r), None);
        let same = owner("ses_a");
        assert!(starts_attempt(&r, State::Assigned, Reason::Allowed, &same));
        assert_eq!(
            hand_off(&r, State::Assigned, Reason::Allowed, &same),
            (State::Assigned, Reason::Allowed)
        );
    }

    fn escalation_desc(row: &AssignmentRow) -> String {
        format!(
            "escalated {:?} go-ahead {:?}",
            row.intent.at, row.go_ahead_at
        )
    }

    #[test]
    #[allow(clippy::too_many_lines, reason = "one row per case of the table")]
    fn hand_off_table() {
        use Reason as R;
        use State as S;
        // (state, tier, attempts, go-ahead, to, reason, owner) -> (state, reason, starts)
        let rows = [
            // The default owner of a land conflict starts attempt 1.
            (
                S::Closed,
                "land",
                0,
                false,
                S::Assigned,
                R::Default,
                "ses_b",
                (S::Assigned, R::Default, true),
            ),
            // An ask conflict waits for a person, with no attempt started.
            (
                S::Closed,
                "ask",
                0,
                false,
                S::Assigned,
                R::Default,
                "ses_b",
                (S::Blocked, R::Ask, true),
            ),
            (
                S::Closed,
                "ask",
                0,
                true,
                S::Assigned,
                R::Default,
                "ses_b",
                (S::Assigned, R::Default, true),
            ),
            // A claim within the cap starts one; at the cap it is blocked.
            (
                S::Queued,
                "approve",
                1,
                false,
                S::Assigned,
                R::Claimed,
                "ses_b",
                (S::Assigned, R::Claimed, true),
            ),
            (
                S::Queued,
                "approve",
                2,
                false,
                S::Assigned,
                R::Claimed,
                "ses_b",
                (S::Blocked, R::Attempts, true),
            ),
            // Following and returning carry the attempt on, even at the cap.
            (
                S::Assigned,
                "approve",
                2,
                false,
                S::Assigned,
                R::Followed,
                "ses_b",
                (S::Assigned, R::Followed, false),
            ),
            (
                S::Queued,
                "approve",
                2,
                false,
                S::Assigned,
                R::Returned,
                "ses_b",
                (S::Assigned, R::Returned, false),
            ),
            (
                S::Queued,
                "approve",
                1,
                false,
                S::Assigned,
                R::Returned,
                "ses_b",
                (S::Assigned, R::Returned, false),
            ),
            // A priority change keeps the session: no attempt.
            (
                S::Assigned,
                "approve",
                2,
                false,
                S::Assigned,
                R::Assigned,
                "ses_a",
                (S::Assigned, R::Assigned, false),
            ),
            // The last attempt ending leaves it for a person, not the queue.
            (
                S::Assigned,
                "land",
                2,
                false,
                S::Queued,
                R::OwnerEnded,
                "ses_a",
                (S::Blocked, R::Attempts, false),
            ),
            (
                S::Assigned,
                "land",
                1,
                false,
                S::Queued,
                R::Released,
                "ses_a",
                (S::Queued, R::Released, false),
            ),
            // A person taking it over is not an attempt.
            (
                S::Blocked,
                "ask",
                0,
                false,
                S::Taken,
                R::Taken,
                "",
                (S::Taken, R::Taken, false),
            ),
        ];
        for (state, tier, attempts, go_ahead, to, reason, session, expected) in rows {
            let mut r = row(state, tier, attempts);
            if go_ahead {
                r.go_ahead_at = Some(Timestamp(1));
            }
            let o = owner(session);
            let (got_state, got_reason) = hand_off(&r, to, reason, &o);
            let starts = starts_attempt(&r, to, reason, &o);
            assert_eq!(
                (got_state, got_reason, starts),
                expected,
                "{state:?} {tier} {attempts} {go_ahead} -> {to:?} {reason:?}"
            );
        }
        // R3.29 test 2: a go-ahead that returns an escalation to the session
        // that escalated it is the same attempt; to another session it is a
        // new one.
        let escalated = escalated_row(S::Blocked, "land", 1, "ses_a", 10, Some(20));
        let same = owner("ses_a");
        assert_eq!(
            hand_off(&escalated, S::Assigned, R::Allowed, &same),
            (S::Assigned, R::Allowed)
        );
        assert!(!starts_attempt(&escalated, S::Assigned, R::Allowed, &same));
        let other = owner("ses_b");
        assert_eq!(
            hand_off(&escalated, S::Assigned, R::Allowed, &other),
            (S::Assigned, R::Allowed)
        );
        assert!(starts_attempt(&escalated, S::Assigned, R::Allowed, &other));
    }

    #[test]
    fn grants_make_room() {
        let mut r = row(State::Blocked, "land", 2);
        assert_eq!(blocked(&r), Some(Block::Attempts));
        grant(&mut r, Some("idn_1"), None, Timestamp(5));
        assert_eq!((r.granted, limit(&r), blocked(&r)), (1, 3, None));
        assert_eq!(r.go_ahead_at, Some(Timestamp(5)));
        // An ask conflict under its cap: the go-ahead alone unblocks it.
        let mut ask = row(State::Blocked, "ask", 0);
        assert_eq!(blocked(&ask), Some(Block::Ask));
        grant(&mut ask, Some("idn_1"), None, Timestamp(5));
        assert_eq!((ask.granted, blocked(&ask)), (0, None));
        // Explicit attempts are added; attempts past the limit first.
        let mut over = row(State::Assigned, "land", 4);
        grant(&mut over, None, Some(2), Timestamp(5));
        assert_eq!((limit(&over), over.attempts), (6, 4));
    }

    #[test]
    fn approval_table() {
        // (state at close, tier, resolver actor) -> needs approval
        let rows = [
            (State::Assigned, "land", Some("agent"), false),
            (State::Assigned, "land", None, false),
            (State::Assigned, "approve", Some("agent"), true),
            (State::Assigned, "approve", None, true),
            (State::Assigned, "ask", Some("agent"), true),
            (State::Blocked, "land", Some("agent"), true),
            (State::Queued, "land", None, false),
            (State::Assigned, "approve", Some("human"), false),
            (State::Taken, "ask", None, false),
            (State::Taken, "approve", Some("agent"), true),
            (State::Blocked, "ask", Some("human"), false),
        ];
        for (state, tier, actor, expected) in rows {
            let resolver = actor.map_or(Resolver::Unrecorded, Resolver::Actor);
            assert_eq!(
                approval(&row(state, tier, 1), resolver),
                expected,
                "{state:?} {tier} {actor:?}"
            );
        }
        // R3.29 test 3: an escalated resolution needs a sign-off whatever the
        // tier; a person's own still needs none.
        let escalated = escalated_row(State::Assigned, "land", 1, "ses_a", 10, Some(20));
        assert!(approval(&escalated, Resolver::Actor("agent")));
        assert!(approval(&escalated, Resolver::Unrecorded));
        assert!(!approval(&escalated, Resolver::Actor("human")));
        let taken = escalated_row(State::Taken, "land", 1, "ses_a", 10, Some(20));
        assert!(!approval(&taken, Resolver::Unrecorded));
        assert!(!approval(
            &row(State::Assigned, "land", 1),
            Resolver::Actor("agent")
        ));
        // A record-only resolver counts as a person in no state.
        assert!(approval(
            &row(State::Taken, "approve", 1),
            Resolver::RecordOnly
        ));
        assert!(!approval(
            &row(State::Assigned, "land", 1),
            Resolver::RecordOnly
        ));
    }

    #[test]
    fn a_narrowing_conflict_keeps_its_strictest_tier() {
        let columns = |tier: &str, cap: u32, sha: &str, error: Option<&str>| TierColumns {
            tier: Some(tier.to_owned()),
            cap: Some(cap),
            policy_sha256: Some(sha.to_owned()),
            error: error.map(str::to_owned),
            ..TierColumns::default()
        };
        let pick = |old: TierColumns, new: TierColumns| {
            let got = merged(&old, new);
            (got.tier.unwrap(), got.cap.unwrap())
        };
        // Same policy: never less strict, never more attempts.
        assert_eq!(
            pick(
                columns("approve", 3, "p", None),
                columns("land", 5, "p", None)
            ),
            ("approve".to_owned(), 3)
        );
        assert_eq!(
            pick(columns("land", 5, "p", None), columns("ask", 2, "p", None)),
            ("ask".to_owned(), 2)
        );
        // Another policy, or a failed lookup before: the new lookup.
        assert_eq!(
            pick(columns("ask", 3, "p", None), columns("land", 5, "q", None)),
            ("land".to_owned(), 5)
        );
        assert_eq!(
            pick(
                columns("ask", 3, "p", Some("x")),
                columns("land", 5, "p", None)
            ),
            ("land".to_owned(), 5)
        );
        assert_eq!(
            pick(TierColumns::default(), columns("land", 5, "p", None)),
            ("land".to_owned(), 5)
        );
    }

    #[test]
    fn a_failed_lookup_is_ask() {
        let columns = decided(Err("bad".to_owned()), "c0", Some("ab"), "cfl", Timestamp(1));
        assert_eq!(columns.tier.as_deref(), Some("ask"));
        assert_eq!(columns.error.as_deref(), Some("bad"));
        let ok = decided(
            Ok(reef_policy::ConflictDecision {
                tier: Tier::Land,
                attempts: 5,
                rule: Some(0),
            }),
            "c0",
            None,
            "cfl",
            Timestamp(1),
        );
        assert_eq!(
            (ok.tier.as_deref(), ok.cap, ok.rule, ok.policy_sha256),
            (Some("land"), Some(5), Some(0), None)
        );
    }
}
