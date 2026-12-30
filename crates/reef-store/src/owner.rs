//! The ownership fence (ADR 0129 decision 8, G2): one database writes the
//! bucket prefix. A replica may write only on a [`lease`] the bucket gave it,
//! and acts only on rows that hold the record's last commit.

mod beat;
mod driver;
mod lease;
#[cfg(test)]
mod model;
pub(crate) mod record;
mod writes;

use std::time::Duration;

pub(crate) use beat::renamed;
pub(crate) use driver::{Home, Limits, Owner, Tick, identity, parse_record, record_body};
pub(crate) use lease::Held;
pub(crate) use writes::Writes;

/// How often the holder of the lock advances the generation.
pub(crate) const BEAT: Duration = Duration::from_secs(10);
/// How long the holder waits after a beat that failed: longer than a poll, so
/// that another replica can take the lock meanwhile.
pub(crate) const RETRY: Duration = Duration::from_secs(6);
/// Between the starts of two renewals of the lease, and between two tries for
/// the lock. Several fit in a lease, so a few lost GETs cost nothing.
pub(crate) const POLL: Duration = Duration::from_secs(5);
/// The one attempt at the record's GET or PUT.
pub(crate) const RECORD_LIMIT: Duration = Duration::from_secs(5);
/// The longest one step on the lock's session may take: past the server's own
/// `statement_timeout` of 5 s, so that a server that answers is heard.
pub(crate) const STEP_LIMIT: Duration = Duration::from_secs(7);
/// The longest one turn of the heartbeat may take, whatever it waits on.
pub(crate) const TURN_LIMIT: Duration = Duration::from_secs(20);
/// The longest a renewal's read of the row may take.
pub(crate) const POLL_LIMIT: Duration = Duration::from_secs(5);

const _: () = assert!(RETRY.as_secs() > POLL.as_secs());
const _: () = assert!(STEP_LIMIT.as_secs() < TURN_LIMIT.as_secs());
// A renewal that waits out its limits is followed by one that renews in time.
const _: () = assert!(
    POLL.as_secs() + POLL_LIMIT.as_secs() + RECORD_LIMIT.as_secs() < lease::LEASE.as_secs()
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_holder_leaves_the_lock_for_longer_than_a_poll() {
        let wait = Tick::Failed.wait(BEAT, RETRY, POLL);
        assert!(
            wait > POLL,
            "no other replica is sure to try within {wait:?}"
        );
    }
}
