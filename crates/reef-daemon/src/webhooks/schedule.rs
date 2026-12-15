//! The webhook retry schedule and the status table (R3.46, ADR 0120).

use std::time::Duration;

use super::RETRY_WAITS;

/// How long after a failed attempt `n` (1-based) the next waits, with
/// `jitter` in `[-0.1, 0.1]`, never under 1 second.
pub(crate) fn retry_wait(attempt: u32, jitter: f64) -> Duration {
    let base = RETRY_WAITS
        .get(usize::try_from(attempt.saturating_sub(1)).unwrap_or(0))
        .copied()
        .unwrap_or(Duration::from_secs(1));
    let factor = 1.0 + jitter.clamp(-0.1, 0.1);
    let scaled = Duration::from_secs_f64(base.as_secs_f64() * factor);
    scaled.max(Duration::from_secs(1))
}

/// What an answer's status means for a runner (R3.46).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// A 2xx: the runner has the notice.
    Sent,
    /// 410: the runner is gone; stop.
    Gone,
    /// 429: slow down, honouring `Retry-After`.
    Slow,
    /// Everything else, a 404 and a 3xx included: try again later.
    Retry,
}

/// The status table for webhooks: unlike push's, 404 is usually a runner
/// restarting and its own 3xx is not followed, so both retry.
pub(crate) fn verdict(status: u16) -> Verdict {
    match status {
        200..=299 => Verdict::Sent,
        410 => Verdict::Gone,
        429 => Verdict::Slow,
        _ => Verdict::Retry,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schedule() {
        let waits = [
            Duration::from_secs(5),
            Duration::from_mins(5),
            Duration::from_mins(30),
            Duration::from_hours(2),
            Duration::from_hours(5),
            Duration::from_hours(10),
        ];
        for (index, expected) in waits.into_iter().enumerate() {
            let attempt = u32::try_from(index + 1).unwrap();
            assert_eq!(retry_wait(attempt, 0.0), expected);
            let low = retry_wait(attempt, -0.1);
            let high = retry_wait(attempt, 0.1);
            assert!(low <= expected && expected <= high, "{attempt}");
            assert!(
                low.as_secs_f64() >= expected.as_secs_f64() * 0.9 - 1e-6,
                "{attempt}: {low:?}"
            );
            assert!(
                high.as_secs_f64() <= expected.as_secs_f64() * 1.1 + 1e-6,
                "{attempt}: {high:?}"
            );
            assert!(retry_wait(attempt, -1.0) >= Duration::from_secs(1));
        }
        assert!(retry_wait(1, -0.1) >= Duration::from_secs(1));
    }

    #[test]
    fn verdicts() {
        for status in [200, 202, 204] {
            assert_eq!(verdict(status), Verdict::Sent, "{status}");
        }
        assert_eq!(verdict(410), Verdict::Gone);
        assert_eq!(verdict(429), Verdict::Slow);
        for status in [301, 302, 400, 404, 500, 502, 503] {
            assert_eq!(verdict(status), Verdict::Retry, "{status}");
        }
    }
}
