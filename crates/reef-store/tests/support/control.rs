//! The conformance suite's hooks into a served store. So far the clock; each
//! later service adds the hooks its cases use.

use std::sync::Arc;
use std::time::Duration;

use reef_store::clock::Clock as _;
use reef_store::testing::ManualClock;
use reef_store_testing::conformance::Control;

pub(crate) struct ServerControl {
    pub(crate) clock: Arc<ManualClock>,
}

impl Control for ServerControl {
    fn advance_clock(&self, by: Duration) -> bool {
        self.clock.advance(by);
        true
    }

    fn now_ms(&self) -> Option<i64> {
        Some(self.clock.now_ms())
    }
}
