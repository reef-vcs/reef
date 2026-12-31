//! The store client against `MemoryStore`, and against a fake store that
//! misbehaves, over TLS on loopback with tokio's paused clock.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

mod confirm;
mod fake;
mod hostile;
mod limits;
mod outcome;
mod positions;
mod proxy;
mod push;
mod retry;
mod short_log;
mod support;
mod token;
mod transport;
mod update_refs;
