//! Instruction webhooks (R3.46, ADR 0120): telling a runner the operator
//! controls that an instruction waits. This module holds the Standard
//! Webhooks signer, the retry schedule and the payload in PR 2's first
//! steps; delivery follows.

#![allow(
    dead_code,
    reason = "the schedule, payload and constants are used by delivery in the next commit (R3.46 PR 2)"
)]

pub(crate) mod payload;
pub(crate) mod schedule;
pub(crate) mod sign;

use std::time::Duration;

use crate::db::CommentEventRow;

/// After attempt n (1-based) fails, the next waits
/// [`RETRY_WAITS`][n - 1], ±10 %.
pub(crate) const RETRY_WAITS: [Duration; 6] = [
    Duration::from_secs(5),
    Duration::from_mins(5),
    Duration::from_mins(30),
    Duration::from_hours(2),
    Duration::from_hours(5),
    Duration::from_hours(10),
];
/// The last attempt is the seventh, about 17 h 35 min after the first.
pub(crate) const MAX_ATTEMPTS: u32 = 7;
/// The most `[[webhooks]]` entries a config may hold.
pub(crate) const MAX_ENDPOINTS: usize = 8;
/// The largest message the daemon builds.
pub(crate) const MAX_PAYLOAD: usize = 16 << 10;
/// The longest `delay` a `[[webhooks]]` entry may name.
pub(crate) const MAX_DELAY: Duration = Duration::from_hours(1);
/// How recent a pending instruction reconcile enqueues.
pub(crate) const RECONCILE_WINDOW: Duration = Duration::from_hours(1);
/// The most due rows one pass takes.
pub(crate) const DUE_BATCH: usize = 64;
/// How long a quote may take (PR 3).
pub(crate) const QUOTE_TIMEOUT: Duration = Duration::from_secs(5);

/// What a committed comment event asks of delivery (R3.46, d1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EventAction {
    /// The instruction entered `pending` from creation or confirmation.
    Enqueue,
    /// It left `pending` before a 2xx: skip a waiting delivery with this
    /// reason.
    Skip(String),
    /// Nothing to do for delivery.
    Ignore,
}

/// The delivery action for one committed event.
pub(crate) fn event_action(event: &CommentEventRow) -> EventAction {
    let from = event.from_state.as_deref();
    let to = event.to_state.as_deref();
    match (from, to) {
        (None | Some("awaiting_confirmation"), Some("pending")) => EventAction::Enqueue,
        (Some("pending"), Some("delivered" | "running")) => EventAction::Skip(format!(
            "taken (channel `{}`)",
            event.channel.as_deref().unwrap_or("sdk")
        )),
        (Some("pending"), Some("cancelled")) => {
            EventAction::Skip(format!("cancelled (`{}`)", event.cause))
        }
        _ => EventAction::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::CommentEventRow;
    use crate::model::RepoId;

    fn event(from: Option<&str>, to: Option<&str>) -> CommentEventRow {
        CommentEventRow {
            repo_id: "aaaa000000000001".parse::<RepoId>().unwrap(),
            from_state: from.map(str::to_owned),
            to_state: to.map(str::to_owned),
            cause: "request".into(),
            channel: Some("hook".into()),
            ..CommentEventRow::blank("aaaa000000000001".parse::<RepoId>().unwrap())
        }
    }

    #[test]
    fn enqueues_only_entries_into_pending() {
        assert_eq!(
            event_action(&event(None, Some("pending"))),
            EventAction::Enqueue
        );
        assert_eq!(
            event_action(&event(Some("awaiting_confirmation"), Some("pending"))),
            EventAction::Enqueue
        );
        assert_eq!(
            event_action(&event(Some("delivered"), Some("pending"))),
            EventAction::Ignore,
            "a release creates nothing"
        );
        assert_eq!(
            event_action(&event(None, Some("awaiting_confirmation"))),
            EventAction::Ignore
        );
        // A note's creation has no instruction state.
        let note = CommentEventRow {
            from_state: None,
            to_state: None,
            ..event(None, None)
        };
        assert_eq!(event_action(&note), EventAction::Ignore, "a note");
        assert_eq!(
            event_action(&event(Some("pending"), Some("delivered"))),
            EventAction::Skip("taken (channel `hook`)".into())
        );
        assert_eq!(
            event_action(&event(Some("pending"), Some("running"))),
            EventAction::Skip("taken (channel `hook`)".into())
        );
        let mut cancelled = event(Some("pending"), Some("cancelled"));
        cancelled.cause = "change_final".into();
        assert_eq!(
            event_action(&cancelled),
            EventAction::Skip("cancelled (`change_final`)".into())
        );
    }
}
