//! The conformance suite's hooks into a served store: the clock, and the
//! framing of fetch streams. Each later service adds the hooks its cases use.

use std::sync::Arc;
use std::time::Duration;

use reef_store::clock::Clock as _;
use reef_store::testing::{Framing, ManualClock};
use reef_store_testing::conformance::Control;

pub(crate) struct ServerControl {
    pub(crate) clock: Arc<ManualClock>,
    /// `None` where a test moves the clock alone.
    pub(crate) framing: Option<Framing>,
}

impl Control for ServerControl {
    fn advance_clock(&self, by: Duration) -> bool {
        self.clock.advance(by);
        true
    }

    fn set_frame_bytes(&self, bytes: Option<usize>) -> bool {
        let framing = self.framing.as_ref();
        framing
            .map(|framing| framing.set_frame_bytes(bytes))
            .is_some()
    }

    fn cut_after(&self, frames: Option<u32>) -> bool {
        let framing = self.framing.as_ref();
        framing.map(|framing| framing.cut_after(frames)).is_some()
    }

    fn now_ms(&self) -> Option<i64> {
        Some(self.clock.now_ms())
    }
}
